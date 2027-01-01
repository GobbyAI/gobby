use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow};
use gobby_core::child::ProviderEnvironment;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{AdapterExecution, AdmittedDelivery};
use gobby_ingress::encodes_denial;
use gobby_ingress::envelope::Envelope;
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::engine::external_commands::{
    RunCommandAudit, RunCommandHost, RunCommandPhase, RunCommandStatus,
};
use gobby_workflows::engine::pass::Outcome;
use serde_json::{Map, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::command_host;
use crate::front_door::hook_execution::lanes::{LaneHandles, fixture_handles};
use crate::front_door::hook_execution::{HookExecution, RulePass};
use crate::front_door::hook_runtime::policy::UnboundActivation;
use crate::hook_handlers::test_support::with_hook_database_on_prepared;
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

const HUB: Uuid = Uuid::from_u128(27453);
const SESSION: Uuid = Uuid::from_u128(27454);
const PROJECT: Uuid = Uuid::from_u128(27455);
const EXTERNAL: &str = "fixture-command-audit";

const LIMIT: Duration = Duration::from_secs(3);
/// Several limits: a write still waiting then waits without one.
const UNLIMITED: Duration = Duration::from_secs(20);

struct NoAdmission;

impl AdmissionRelease for NoAdmission {
    fn release(&mut self) {}
}

/// Detaches one background command's audit from the hook, as the `run_command` effect does.
struct Auditing {
    host: Arc<dyn RunCommandHost>,
    done: Mutex<Option<oneshot::Sender<()>>>,
}

impl RuleDriver for Auditing {
    fn evaluate<'a>(
        &'a self,
        _: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        let host = Arc::clone(&self.host);
        let done = self.done.lock().unwrap().take();
        Box::pin(async move {
            let work = Arc::clone(&host);
            host.spawn(Box::pin(async move {
                work.audit(RunCommandAudit {
                    platform_session_id: SESSION,
                    rule_name: "synthetic".into(),
                    rule_id: Uuid::nil(),
                    status: RunCommandStatus::Success,
                    phase: RunCommandPhase::Execution,
                    skill: None,
                    script: None,
                    duration: Duration::ZERO,
                    exit_code: Some(0),
                    stdout_bytes: 0,
                    stderr_bytes: 0,
                    timeout: Duration::from_secs(1),
                    overflow_stream: None,
                    background: true,
                })
                .await;
                // The row may already have failed and dropped its end.
                let _ = done.map(|done| done.send(()));
            }))
            .expect("the row runs on a runtime");
            Ok(DriverOutcome {
                response: Default::default(),
                eager_changes: Map::new(),
                staged_effects: Default::default(),
                outcome: Outcome::ZeroMatch,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

fn before_tool() -> AdmittedDelivery {
    AdmittedDelivery {
        envelope: Envelope {
            hook_type: "pre-tool-use".into(),
            source: "claude".into(),
            input_data: json!({
                "session_id": EXTERNAL,
                "project_id": PROJECT.to_string(),
                "hook_event_name": "PreToolUse",
                "tool_name": "Read",
                "tool_input": {"file_path": "README.md"},
            }),
            critical: false,
            enqueued_at: None,
            response_capability: json!(1),
        },
        admitted_header: None,
        live_decision_id: None,
        platform_session_id: Some(SESSION.to_string()),
        verified_agent: None,
        key_machine: None,
        agent_run: false,
        replayed: false,
        interaction_authority: None,
        peer: None,
        scope: EpochScope::Local,
        hub: Some(HUB),
        deadline: Instant::now() + Duration::from_secs(15),
        admission: Box::new(NoAdmission),
    }
}

/// The audit of a command a hook left running ends within the hook's write limit too, although
/// the hook itself is long done. Before that, while its session is not visible yet, the same call
/// is denied and reaches no rule.
#[test]
fn a_held_audit_of_a_background_command_ends() -> anyhow::Result<()> {
    let holder = Mutex::new(None);
    let prepare = |url: &str| {
        let mut client = connect_readwrite_without_grant(url)?;
        client.batch_execute(&format!(
            "BEGIN;
             INSERT INTO users (id, email, name, password_hash)
             VALUES ('{HUB}', 'fixture@example.test', 'Fixture', 'unused');
             INSERT INTO machines (id, owner_user_id) VALUES ('{HUB}', '{HUB}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ('{SESSION}', '{EXTERNAL}', '{HUB}', 'claude', '{PROJECT}')"
        ))?;
        *holder.lock().unwrap() = Some(client);
        Ok(())
    };
    // The client blocks on a runtime of its own, so it cannot run on the test's thread.
    let store_session_and_hold_audit = || {
        std::thread::scope(|scope| {
            let stored = scope.spawn(|| -> anyhow::Result<()> {
                let mut holder = holder.lock().unwrap();
                let client = holder.as_mut().context("the holder")?;
                client.batch_execute("COMMIT")?;
                client.batch_execute("BEGIN; LOCK TABLE workflow_audit_log IN SHARE MODE")?;
                Ok(())
            });
            stored.join().map_err(|_| anyhow!("the holder panicked"))?
        })
    };
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    with_hook_database_on_prepared(&mut runtime, prepare, async |pool| {
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("machine_id"), HUB.to_string())?;
        let host = command_host(
            Arc::clone(&pool),
            home.path().to_owned(),
            ProviderEnvironment::new(),
            home.path().join("no-watchdog"),
        );
        let (done, audited) = oneshot::channel();
        let publisher = || Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default()));
        let mut extensions = Extensions::new();
        let driver = Arc::new(Auditing {
            host,
            done: Mutex::new(Some(done)),
        });
        extensions.insert(RulePass {
            driver: driver.clone(),
            tools: Arc::new(NativeToolsSlot::default()),
            activation: Arc::new(UnboundActivation),
            composer: None,
        });
        extensions.insert(LaneHandles {
            comms_mirror_read: None,
            hub: HUB,
            ..fixture_handles(Arc::clone(&pool), publisher())
        });
        let (config_publisher, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([(
                "hooks.adapter_timeout".to_owned(),
                json!(LIMIT.as_secs_f64()),
            )])),
        });
        let door = HookExecution::new(FamilyContext::new(ContextParts {
            publisher: publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.path().to_owned(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        }));
        let ruled = || driver.done.lock().unwrap().is_none();
        let unseen = door
            .execute(before_tool())
            .await
            .map_err(|error| anyhow!("the call without a visible session failed: {error:?}"))?;
        let unseen = unseen.response;
        assert!(encodes_denial(&unseen), "the tool could run: {unseen:?}");
        assert!(!ruled(), "a rule ran without a visible session");

        store_session_and_hold_audit()?;
        let answer = door
            .execute(before_tool())
            .await
            .map_err(|error| anyhow!("guard: the hook was refused: {error:?}"))?;
        anyhow::ensure!(
            ruled(),
            "guard: the hook never reached the rule driver: {:?}",
            answer.response
        );
        tokio::time::timeout(UNLIMITED, audited)
            .await
            .context("the audit waits on the held lock without a limit")?
            .context("guard: the hook detached no audit")?;
        let stored: i64 = pool
            .get()
            .await?
            .query_one("SELECT COUNT(*) FROM workflow_audit_log", &[])
            .await?
            .try_get(0)?;
        assert_eq!(stored, 0, "guard: the audit was not held");
        Ok(())
    })?;
    drop(holder);
    Ok(())
}
