use std::io::Cursor;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::adapters::agy::{AgyAdapter, AgyAdmission};
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::envelope::AdapterDelivery;
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, bind_lookup_row};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::TurnDisposition;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout, memory::ScriptedCheckout};
use serde_json::json;

use super::*;
use crate::front_door::hook_execution::lanes::preparation::tests::handles;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

const HUB: Uuid = Uuid::from_u128(0xa671_0000_0000_4000_8000_0000_0000_0001);
const USER: Uuid = Uuid::from_u128(0xa671_0000_0000_4000_8000_0000_0000_0002);
const PROJECT: Uuid = Uuid::from_u128(0xa671_0000_0000_4000_8000_0000_0000_0003);
const SESSION: Uuid = Uuid::from_u128(0xa671_0000_0000_4000_8000_0000_0000_0004);
const EXTERNAL: &str = "a6710000-0000-4000-8000-000000000005";
const REPORT: &str = "Waiting for feedback";

#[test]
fn a_cli_claim_refuses_a_different_materialized_launch_session() -> Result<()> {
    use crate::front_door::hook_execution::replay_evidence::{AdmittedLaunchRun, DeliveryCaller};

    run(async |fixture| {
        let mut row = fixture
            .rows()
            .get(SESSION)
            .await?
            .context("materialized row")?;
        let run = Uuid::new_v4();
        row.agent_run_id = Some(run);
        let caller = DeliveryCaller {
            cli_launch_run: Some(AdmittedLaunchRun {
                run,
                session: row.id,
                project: row.project_id,
                machine: row.machine_id,
                source: row.source.clone(),
            }),
            ..DeliveryCaller::default()
        };
        assert!(caller.matches_launch_start(&row, None));
        row.id = Uuid::new_v4();
        assert!(!caller.matches_launch_start(&row, Some(row.id)));
        Ok(())
    })
}

struct NoHelp;

impl HelpRouting for NoHelp {
    fn help_prefix(&self, _: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

fn agy_event(hook_type: &str) -> Result<HookEvent> {
    let delivery = AdapterDelivery {
        source: "agy",
        hook_type,
        key: None,
        platform_session_id: None,
        enqueued_at: None,
        input_data: json!({
            "conversationId": EXTERNAL,
            "executionNum": 1,
            "invocationNum": 1,
            "turn_id": "one-turn",
            "attention_metadata": {"text": REPORT, "ttl_ms": 60_000},
        }),
    };
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut checkout = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    AgyAdapter::new(EpochScope::Local, AgyAdmission::default(), &NoHelp)
        .translate_event(&delivery, &mut checkout, None::<&mut Cursor<Vec<u8>>>)?
        .context("AGY lifecycle event")
}

fn database() -> Result<RunDatabase> {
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
    let mut client = connect_readwrite_without_grant(database.url())?;
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
             ('{USER}', 'after-agent@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{HUB}', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'after-agent-fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, session_type)
         VALUES ('{SESSION}', '{EXTERNAL}', '{HUB}', 'agy', '{PROJECT}', 'active', 'terminal');"
    ))?;
    Ok(database)
}

struct Fixture {
    lanes: Lanes,
    status: StatusSink,
}

fn run(case: impl AsyncFnOnce(Fixture) -> Result<()>) -> Result<()> {
    let database = database()?;
    let home = tempfile::tempdir()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 3,
                    application_name: "gobby-gdaemon-after-agent-door-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            let path = home.path().to_path_buf();
            let publisher = Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default()));
            let mut handles = handles(pool, publisher);
            handles.hub = HUB;
            handles.home = path.clone();
            handles.user_home = path.clone();
            handles.transcripts = Arc::new(TranscriptHost::new(Arc::clone(&handles.pool), path));
            case(Fixture {
                lanes: Lanes::build(handles, None),
                status: Arc::new(|_| {}),
            })
            .await
        })
}

impl Fixture {
    fn rows(&self) -> HookRows<'_> {
        HookRows::new(&self.lanes.handles.pool, &self.status, None, HUB)
    }

    async fn deliver(
        &self,
        event: &mut HookEvent,
        origin: Option<BindingOrigin>,
        shutting_down: bool,
    ) -> Result<()> {
        let rows = self.rows();
        let row = rows.get(SESSION).await?.context("seeded AGY session")?;
        let binding = origin.map(|origin| {
            bind_lookup_row(
                event,
                EpochScope::Local,
                &HUB.to_string(),
                Some(BindingRow {
                    id: row.id.to_string(),
                    machine_id: Some(row.machine_id.to_string()),
                    project_id: row.project_id.to_string(),
                    source: row.source.clone(),
                    external_id: row.external_id.clone(),
                    session_type: row.session_type.clone(),
                    terminal_context: row.terminal_context.clone(),
                }),
                origin,
            )
        });
        let bound = if let Some(binding) = binding {
            binding.context("the fixture's session is admitted")?;
            Some(&row)
        } else {
            None
        };
        let door = DoorHandlers {
            live_event: &Value::Null,
            delivery: &AdmittedHookDelivery::in_process(),
            completion: None,
            skipped_begin: &OnceLock::new(),
            launch_submission: &OnceLock::new(),
            lanes: &self.lanes,
            rows: &rows,
            bound,
            picked: &OnceLock::new(),
            project: PROJECT,
            local: true,
            scope: EpochScope::Local,
            shutting_down,
            deadline: Instant::now() + Duration::from_secs(10),
            rest: UnboundHandlers {
                session: bound.map(|row| row.id),
            },
        };
        door.handle_event(event).await?;
        Ok(())
    }

    async fn attention(&self) -> Option<String> {
        self.lanes
            .handles
            .attention
            .get_metadata(&format!("session:{SESSION}"))
            .await
            .map(|report| report.text)
    }

    async fn status(&self) -> Result<Option<String>> {
        Ok(self
            .rows()
            .get(SESSION)
            .await?
            .context("seeded AGY session")?
            .status)
    }

    fn jobs(&self) -> usize {
        self.lanes.handles.recovery.scheduled_jobs()
    }
}

#[test]
fn completed_after_agent_finishes_the_admitted_parent_and_queues_one_job() -> Result<()> {
    run(async |fixture| {
        let mut event = agy_event("PostInvocation")?;
        event.lifecycle.turn_disposition = TurnDisposition::Completed;
        event
            .metadata
            .insert("_native_subagent_binding".into(), json!(true));
        fixture
            .deliver(&mut event, Some(BindingOrigin::Ordinary), false)
            .await?;
        assert_eq!(fixture.attention().await.as_deref(), Some(REPORT));
        assert_eq!(fixture.status().await?.as_deref(), Some("idle"));
        assert_eq!(
            fixture.jobs(),
            1,
            "an untrusted child marker cannot suppress mirroring"
        );
        Ok(())
    })
}

#[test]
fn completed_after_agent_during_shutdown_applies_attention_without_ending_the_turn() -> Result<()> {
    run(async |fixture| {
        let mut event = agy_event("PostInvocation")?;
        event.lifecycle.turn_disposition = TurnDisposition::Completed;
        fixture
            .deliver(&mut event, Some(BindingOrigin::Ordinary), true)
            .await?;
        assert_eq!(fixture.attention().await.as_deref(), Some(REPORT));
        assert_eq!(fixture.status().await?.as_deref(), Some("active"));
        assert_eq!(fixture.jobs(), 1, "shutdown gates lifecycle, not mirroring");
        Ok(())
    })
}

#[test]
fn completed_after_agent_finishes_the_verified_child_without_queuing_a_job() -> Result<()> {
    run(async |fixture| {
        let mut event = agy_event("PostInvocation")?;
        event.lifecycle.turn_disposition = TurnDisposition::Completed;
        fixture
            .deliver(&mut event, Some(BindingOrigin::NativeChild), false)
            .await?;
        assert_eq!(fixture.attention().await.as_deref(), Some(REPORT));
        assert_eq!(fixture.status().await?.as_deref(), Some("idle"));
        assert_eq!(fixture.jobs(), 0);
        Ok(())
    })
}

#[test]
fn completed_after_agent_without_a_bound_session_has_no_effects() -> Result<()> {
    run(async |fixture| {
        let mut event = agy_event("PostInvocation")?;
        event.lifecycle.turn_disposition = TurnDisposition::Completed;
        fixture.deliver(&mut event, None, false).await?;
        assert_eq!(fixture.attention().await, None);
        assert_eq!(fixture.status().await?.as_deref(), Some("active"));
        assert_eq!(fixture.jobs(), 0);
        Ok(())
    })
}

#[test]
fn agy_stop_then_raw_post_invocation_queues_only_the_stop_completion() -> Result<()> {
    run(async |fixture| {
        let mut stop = agy_event("Stop")?;
        assert_eq!(stop.event_type, HookEventType::Stop);
        assert_eq!(stop.lifecycle.turn_disposition, TurnDisposition::Completed);
        fixture
            .deliver(&mut stop, Some(BindingOrigin::Ordinary), false)
            .await?;
        assert_eq!(fixture.jobs(), 1, "Stop queues the completion job");
        let mut after = agy_event("PostInvocation")?;
        assert_eq!(after.event_type, HookEventType::AfterAgent);
        assert_eq!(after.lifecycle.turn_disposition, TurnDisposition::Unknown);
        assert_eq!(
            stop.lifecycle.provider_turn_key,
            after.lifecycle.provider_turn_key
        );
        fixture
            .deliver(&mut after, Some(BindingOrigin::Ordinary), false)
            .await?;
        assert_eq!(fixture.attention().await.as_deref(), Some(REPORT));
        assert_eq!(
            fixture.jobs(),
            1,
            "raw PostInvocation adds no completion job"
        );
        assert_eq!(fixture.status().await?.as_deref(), Some("idle"));
        Ok(())
    })
}
