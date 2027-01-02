//! Agent instructions and their receipt effects on an isolated migrated hub.

use std::sync::Arc;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::hook_deferred_activation::{
    AgentInstructions, agent_instructions::HubAgentInstructions,
};
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Value, json};

use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const EFFECTS: &str = "_gobby_staged_effects";

fn fixture(variables: Value, turn_count: i32) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "grok", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET turn_count = $1 WHERE id = $2::text::uuid",
        &[&turn_count, &SESSION],
    )?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&SESSION, &variables.to_string()],
    )?;
    for (project, name, persona, agent) in [
        (None, "fixture-persona", Some("global persona"), None),
        (
            Some(PROJECT),
            "fixture-persona",
            Some("Project {{ seat_context.label }} / {{ project_policy.label }}"),
            None,
        ),
        (
            Some(PROJECT),
            "fixture-refused",
            Some("Seat {{ seat_context.label.__class__.__mro__ }}"),
            None,
        ),
        (
            Some(PROJECT),
            "fixture-agent",
            None,
            Some("Spawned preamble"),
        ),
    ] {
        let mut body = json!({"name":name,"prompts":{},"workflows":{"rule_selectors":{}}});
        if let Some(persona) = persona {
            body["surfaces"] = json!(["persona"]);
            body["prompts"]["persona"] = json!(persona);
        }
        if let Some(agent) = agent {
            body["prompts"]["agent"] = json!(agent);
        }
        admin.execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::jsonb, true)",
            &[&project, &name, &body.to_string()],
        )?;
    }
    Ok(hub)
}

fn variables(hub: &Hub) -> Result<Value> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let row = admin.query_one(
        "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok(serde_json::from_str(&row.get::<_, String>(0))?)
}

async fn session(hub: &Hub) -> Result<SessionRow> {
    let status: StatusSink = Arc::new(|_| {});
    HookRows::new(&hub.pool, &status, None, uuid(HUB)?)
        .get(uuid(SESSION)?)
        .await
        .map_err(|err| anyhow::anyhow!("{err:?}"))?
        .ok_or_else(|| anyhow::anyhow!("fixture session unavailable"))
}

fn inject(hub: &Hub, response: &mut HookResponse) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let session = session(hub).await?;
        let event = HookEvent {
            event_type: HookEventType::SessionStart,
            session_id: EXTERNAL.to_owned(),
            source: SessionSource::Grok,
            timestamp: time::OffsetDateTime::UNIX_EPOCH,
            data: Default::default(),
            machine_id: Some(HUB.to_owned()),
            cwd: None,
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata: Default::default(),
            lifecycle: Default::default(),
        };
        HubAgentInstructions::new(Arc::clone(&hub.pool))
            .inject(&event, &session, response)
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))
    })
}

#[test]
fn first_delivery_prepends_the_project_persona_and_stages_injection() -> Result<()> {
    let initial = json!({
        "_agent_type": "fixture-agent",
        "_persona_name": "fixture-persona",
        "seat_context": {"label":"seat"},
        "project_policy": {"label":"policy"}
    });
    let hub = fixture(initial.clone(), 0)?;
    let mut response = HookResponse::default();
    response.add_context([("earlier".into(), "startup context".into())], false);
    response
        .metadata
        .insert(EFFECTS.to_owned(), json!({"pending_message_ids":["other"]}));
    inject(&hub, &mut response)?;
    assert_eq!(
        response.context.as_deref(),
        Some("Project seat / policy\n\nstartup context")
    );
    assert_eq!(response.context_contributors()[0].0, "agent_prompt");
    assert_eq!(
        response.metadata[EFFECTS],
        json!({
            "pending_message_ids":["other"], "session_id": SESSION,
            "session_variables": {
                "_agent_context_injected": true,
                "_agent_identity_reinject": false,
                "_agent_context_rehydrate_pending": false
            }
        })
    );
    assert_eq!(variables(&hub)?, initial);
    Ok(())
}

#[test]
fn a_completed_injection_skips_ordinary_replay() -> Result<()> {
    let initial = json!({"_agent_type":"fixture-agent", "_agent_context_injected":true});
    let hub = fixture(initial.clone(), 0)?;
    let mut response = HookResponse::default();
    inject(&hub, &mut response)?;
    assert!(response.context.is_none());
    assert!(!response.metadata.contains_key(EFFECTS));
    assert_eq!(variables(&hub)?, initial);
    Ok(())
}

#[test]
fn prior_activity_marks_injected_without_delivering_old_context() -> Result<()> {
    let hub = fixture(json!({"_persona_name":"fixture-persona"}), 1)?;
    let mut response = HookResponse::default();
    inject(&hub, &mut response)?;
    assert!(response.context.is_none());
    assert!(!response.metadata.contains_key(EFFECTS));
    assert_eq!(variables(&hub)?["_agent_context_injected"], true);
    Ok(())
}

/// Python delivers no prompt and allows the hook (`_agent.py:267`, `hook_manager.py:496-498`).
/// Both native callers log and skip a `Handler` error; another kind would refuse the hook when a
/// session is activated late.
#[test]
fn a_prompt_the_sandbox_refuses_is_a_skipped_handler_error() -> Result<()> {
    let initial = json!({
        "_persona_name": "fixture-refused",
        "seat_context": {"label":"seat"}
    });
    let hub = fixture(initial.clone(), 0)?;
    let mut response = HookResponse::default();
    let error = inject(&hub, &mut response).expect_err("the refused prompt is not delivered");
    assert!(error.to_string().starts_with("Handler {"), "{error}");
    assert!(response.context.is_none());
    assert!(!response.metadata.contains_key(EFFECTS));
    assert_eq!(variables(&hub)?, initial);
    Ok(())
}

#[test]
fn spawned_rehydration_uses_the_agent_surface_and_stages_drift_clear() -> Result<()> {
    let initial = json!({
        "_agent_type":"fixture-agent", "_persona_name":"fixture-persona", "is_spawned_agent":true,
        "_agent_context_injected":true, "_agent_context_rehydrate_pending":true,
        "_agent_definition_drift":"Definition updated"
    });
    let hub = fixture(initial.clone(), 2)?;
    let mut response = HookResponse::default();
    inject(&hub, &mut response)?;
    assert_eq!(
        response.context.as_deref(),
        Some("Spawned preamble\n\nDefinition updated")
    );
    assert_eq!(
        response.metadata[EFFECTS]["session_variables"],
        json!({
            "_agent_context_injected": true,
            "_agent_identity_reinject": false,
            "_agent_context_rehydrate_pending": false,
            "_agent_definition_drift": null
        })
    );
    assert_eq!(variables(&hub)?, initial);
    Ok(())
}
