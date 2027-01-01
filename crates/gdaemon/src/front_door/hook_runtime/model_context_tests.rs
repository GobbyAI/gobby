use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use axum::http::{HeaderMap, HeaderValue, Request};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_ingress::adapter_execution::{AdapterExecution, AdmittedDelivery};
use gobby_ingress::envelope::Envelope;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
    SessionBinding,
};
use gobby_workflows::engine::pass::Outcome;
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::gateway::GatewayPolicy;
use super::policy::{PendingToolContexts, UnboundActivation};
use crate::front_door::hook_execution::lanes::{LaneHandles, fixture_handles};
use crate::front_door::hook_execution::{HookExecution, RulePass};
use crate::front_door::internal_call::VerifiedCredential;
use crate::mcp::authority::EffectAuthority;
use crate::mcp::dispatch::{
    CallContext, CanonicalCall, InstalledScope, PolicyOutcome, PreDispatch,
};
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

#[derive(Default)]
struct PassRecorder(Mutex<Vec<Pass>>);

#[derive(Clone)]
struct Pass {
    source: SessionSource,
    supports_model_context: bool,
    binding: Option<SessionBinding>,
}

impl RuleDriver for PassRecorder {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.0.lock().unwrap().push(Pass {
            source: input.event.source,
            supports_model_context: input.supports_model_context,
            binding: input.session_binding,
        });
        Box::pin(async {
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

struct NoPending;

impl PendingToolContexts for NoPending {
    fn has_pending<'a>(
        &'a self,
        _source: SessionSource,
        _session_id: Uuid,
        _data: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<bool, DriverError>> {
        Box::pin(async { Ok(false) })
    }
}

struct NoAdmission;

impl AdmissionRelease for NoAdmission {
    fn release(&mut self) {}
}

const HUB: Uuid = Uuid::from_u128(7101);
const SESSION: Uuid = Uuid::from_u128(7102);
const PROJECT: Uuid = Uuid::from_u128(7104);
const OTHER_PROJECT: Uuid = Uuid::from_u128(7105);
const OTHER_SESSION: Uuid = Uuid::from_u128(7106);
const EXTERNAL: &str = "fixture-model-context-session";

/// The stored session row, in its own project.
fn row_binding() -> SessionBinding {
    SessionBinding {
        session_id: SESSION,
        machine_id: HUB,
        project_id: PROJECT,
        source: "claude".into(),
        external_id: EXTERNAL.into(),
        agent_matches: false,
    }
}

/// The stored row as the door's rule driver binds it. The delivery has no verified agent, and the
/// binding's contract is that the verified agent, if any, is the row's own (gworkflows
/// engine/driver.rs:41-42, rule_driver.rs:94-99, GREEN 5012), so the hook's binding matches.
/// The gateway gets the same matching binding when its caller speaks for the stored row.
fn hook_binding() -> SessionBinding {
    SessionBinding {
        agent_matches: true,
        ..row_binding()
    }
}

/// Run one pre-tool-use delivery and one gateway call for the stored session within `project`,
/// with `extra` added to the delivery's payload, and return the hook pass and the gateway pass.
fn recorded_passes(
    project: Uuid,
    extra: Value,
    verified: Option<(Uuid, Option<Uuid>)>,
) -> Result<Option<[Pass; 2]>> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let db = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let home = tempfile::tempdir()?;
    let (hub, session, external) = (HUB, SESSION, EXTERNAL);
    let owner = Uuid::from_u128(7103);
    std::fs::write(home.path().join("machine_id"), hub.to_string())?;
    connect_readwrite_without_grant(db.url())?.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{owner}', 'fixture@example.test', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{hub}', '{owner}');
         INSERT INTO projects (id, name)
         VALUES ('{PROJECT}', 'fixture'), ('{OTHER_PROJECT}', 'fixture-other');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id)
         VALUES ('{session}', '{external}', '{hub}', 'claude', '{PROJECT}'),
                ('{OTHER_SESSION}', 'fixture-other-session', '{hub}', 'claude', '{PROJECT}');"
    ))?;

    let pool = Arc::new(Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-model-context-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let driver = Arc::new(PassRecorder::default());
    let mut extensions = Extensions::new();
    extensions.insert(RulePass {
        driver: driver.clone(),
        tools: Arc::new(NativeToolsSlot::default()),
        activation: Arc::new(UnboundActivation),
        composer: None,
    });
    let publisher = Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default()));
    extensions.insert(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        hub,
        ..fixture_handles(Arc::clone(&pool), publisher)
    });
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let door = HookExecution::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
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
    let gateway = GatewayPolicy {
        driver: driver.clone(),
        tools: Arc::new(NativeToolsSlot::default()),
        pending: Arc::new(NoPending),
        provider_contexts: Arc::default(),
        activation: Arc::new(UnboundActivation),
        admission: Arc::default(),
        scope: Arc::new(InstalledScope::fixture(Arc::clone(&pool))),
        composer: None,
        pool,
        hub,
        host: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut input_data = json!({
        "session_id": external,
        "project_id": project.to_string(),
        "hook_event_name": "PreToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": "README.md"},
        "metadata": {"_native_hook_type": "Stop"},
    });
    for (key, value) in extra.as_object().into_iter().flatten() {
        input_data[key] = value.clone();
    }
    runtime
        .block_on(door.execute(AdmittedDelivery {
            envelope: Envelope {
                hook_type: "pre-tool-use".into(),
                source: "claude".into(),
                input_data,
                critical: false,
                enqueued_at: None,
                response_capability: json!(1),
            },
            admitted_header: None,
            live_decision_id: None,
            platform_session_id: Some(session.to_string()),
            verified_agent: None,
            key_machine: None,
            agent_run: false,
            replayed: false,
            interaction_authority: None,
            peer: None,
            scope: EpochScope::Local,
            hub: Some(hub),
            deadline: Instant::now() + Duration::from_secs(15),
            admission: Box::new(NoAdmission),
        }))
        .map_err(|error| anyhow!("native hook delivery failed: {error:?}"))?;

    let mut caller = CallContext::new(session.to_string(), Some(project.to_string()));
    if let Some((verified_session, claimed_run)) = verified {
        let mut parts = Request::new(()).into_parts().0;
        parts
            .extensions
            .insert(Admission::Admitted(Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: verified_session.to_string(),
                project_id: PROJECT.to_string(),
                machine_id: hub.to_string(),
                agent_run_id: claimed_run.map(|run| run.to_string()),
                managed_execution_id: None,
                iat: 0,
                exp: 0,
            })));
        parts.extensions.insert(VerifiedCredential::Bearer {
            authorization: HeaderValue::from_static("Bearer fixture-session"),
            bound: HeaderMap::new(),
        });
        caller.effect_authority = Some(
            runtime
                .block_on(EffectAuthority::from_verified(&parts, &gateway.pool))
                .map_err(|error| anyhow!("fixture caller authority: {error:?}"))?,
        );
    }
    let call = CanonicalCall {
        server: "fixture-server".into(),
        tool: "fixture-tool".into(),
        arguments: Map::new(),
    };
    let result = runtime.block_on(gateway.before(&caller, &call));
    assert!(matches!(result, Ok(PolicyOutcome::Allow)), "{result:?}");
    let passes = driver.0.lock().unwrap().clone();
    drop(gateway);
    drop(door);
    db.teardown()?;
    let passes = passes.try_into();
    Ok(Some(passes.map_err(|seen: Vec<Pass>| {
        anyhow!(
            "expected one hook pass and one gateway pass, saw {}",
            seen.len()
        )
    })?))
}

#[test]
fn model_context_capability_reaches_the_shared_driver() -> Result<()> {
    let Some(passes) = recorded_passes(PROJECT, json!({}), None)? else {
        return Ok(());
    };
    assert_eq!(
        passes.map(|pass| (pass.source, pass.supports_model_context)),
        [
            (SessionSource::Claude, true),
            (SessionSource::Claude, false)
        ]
    );
    Ok(())
}

// The delivery resolves to another project; the binding keeps the session row's own.
#[test]
fn hook_pass_carries_the_verified_session_binding() -> Result<()> {
    let Some([hook, _]) = recorded_passes(OTHER_PROJECT, json!({}), None)? else {
        return Ok(());
    };
    assert_eq!(hook.binding, Some(hook_binding()));
    Ok(())
}

#[test]
fn gateway_pass_carries_the_callers_session_binding() -> Result<()> {
    let Some([_, gateway]) = recorded_passes(PROJECT, json!({}), Some((SESSION, None)))? else {
        return Ok(());
    };
    assert_eq!(gateway.binding, Some(hook_binding()));
    Ok(())
}

#[test]
fn gateway_pass_does_not_match_an_unverified_caller() -> Result<()> {
    let Some([_, gateway]) = recorded_passes(OTHER_PROJECT, json!({}), None)? else {
        return Ok(());
    };
    assert_eq!(gateway.binding, Some(row_binding()));
    Ok(())
}

#[test]
fn gateway_pass_does_not_match_another_verified_session() -> Result<()> {
    let Some([_, gateway]) = recorded_passes(PROJECT, json!({}), Some((OTHER_SESSION, None)))?
    else {
        return Ok(());
    };
    assert_eq!(gateway.binding, Some(row_binding()));
    Ok(())
}

/// The stored row names no run, so a caller that claims one is not its agent, as at the
/// hook door.
#[test]
fn gateway_pass_does_not_match_a_run_the_row_does_not_name() -> Result<()> {
    let claimed = Some((SESSION, Some(Uuid::from_u128(7107))));
    let Some([_, gateway]) = recorded_passes(PROJECT, json!({}), claimed)? else {
        return Ok(());
    };
    assert_eq!(gateway.binding, Some(row_binding()));
    Ok(())
}

#[test]
fn a_payload_cannot_supply_the_session_binding() -> Result<()> {
    let forged = json!({
        "session_id": SESSION,
        "machine_id": Uuid::from_u128(7199),
        "project_id": OTHER_PROJECT,
        "source": "codex",
        "external_id": "forged-external",
    });
    let extra = json!({
        "external_id": "forged-external",
        "session_binding": forged,
        "metadata": {"_native_hook_type": "Stop", "session_binding": forged},
    });
    let Some([hook, _]) = recorded_passes(PROJECT, extra, None)? else {
        return Ok(());
    };
    // Built from the stored row alone: no forged field reaches the binding.
    assert_eq!(hook.binding, Some(hook_binding()));
    Ok(())
}
