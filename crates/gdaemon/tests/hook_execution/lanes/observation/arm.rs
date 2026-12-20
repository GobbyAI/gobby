//! Wave B (#26901) rows for the door's observation arm. Each row drives the production door
//! (`HookExecution`). Today the door's handlers send every observation event, BeforeModel and
//! PostModelSwitch to the unbound rest (lanes/composition/native.rs `DoorHandlers`), so none of
//! the observation ports runs. The reference table is hook_handlers/composer.rs:105-126.
//!
//! Only events a door adapter produces can be driven here. Claude sends the neutral events,
//! the permission events and both model switches. AGY sends BeforeModel for any invocation
//! after the first. No adapter sends AfterModel: Codex `PostModelRequest` is retired (B7f), and
//! neither Grok's nor AGY's table names it, in Rust or in Python.

use std::sync::Arc;

use anyhow::Result;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterOutcome};
use serde_json::{Value, json};

use crate::hook_execution::{
    Built, Delivery, EXTERNAL, HUB, Hub, Logs, PROJECT, Parts, Recorder, SESSION, allow, binding,
    codex_port, run,
};

/// The line the native observation port writes once per observed event
/// (composer/observation_ports.rs `observe`).
const OBSERVED: &str = "Observed hook event";
const ENVELOPE: &str = "n-1767225600000-arm";
const ROOT: &str = "/fixture/checkout";
const DENIED: &str = "toolu_denied";

type Outcome = Result<AdapterOutcome, AdapterExecutionError>;

/// A hub whose `SESSION` is the live `source` session `EXTERNAL` of the fixture project.
fn live_hub(source: &str) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, source, PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET status = 'active' WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok(hub)
}

/// The model the hub stores for `SESSION`.
fn stored_model(hub: &Hub) -> Result<Option<String>> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT model FROM sessions WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok(row.get(0))
}

/// The session's Git-operation claims, keyed by checkout root.
fn claims(hub: &Hub) -> Result<Value> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT variables -> 'git_operation_ownership' FROM session_variables
         WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok(row.get(0))
}

/// A Claude hook of the bound session, named `alias` in its payload, with `fields` added.
fn claude(hub: &Hub, hook_type: &'static str, alias: &str, fields: Value) -> Delivery {
    let mut input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": alias,
    });
    if let (Some(input), Value::Object(fields)) = (input.as_object_mut(), fields) {
        input.extend(fields);
    }
    Delivery::claude(hook_type, EpochScope::Local, input).header(SESSION)
}

/// An AGY invocation of the bound session after its first: AGY reports it as BeforeModel
/// (adapters/agy.rs, `first_invocation`).
fn agy_later_invocation(hub: &Hub, model: &str) -> Delivery {
    let input = json!({
        "conversationId": EXTERNAL,
        "workspacePaths": [hub.project_dir],
        "machine_id": HUB,
        "invocation_num": 2,
        "prompt": "continue",
        "model": model,
    });
    Delivery::claude("PreInvocation", EpochScope::Local, input)
        .header(SESSION)
        .envelope(ENVELOPE)
        .source("agy")
}

/// One delivery through a fresh door over `hub`, under a captured debug log stream.
fn logged(hub: &Hub, parts: Parts, delivery: &Delivery) -> Result<(Outcome, Logs)> {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let door = binding(hub, parts);
    let outcome = tracing::subscriber::with_default(subscriber, || run(&door, delivery))?;
    Ok((outcome, logs))
}

/// The observation lines a delivery wrote.
fn observed(logs: &Logs) -> Vec<String> {
    logs.lines()
        .into_iter()
        .filter(|line| line.contains(OBSERVED))
        .collect()
}

fn pass() -> Parts {
    Parts::with(&Recorder::new(allow))
}

/// B7a (MO1/M4; py hooks/event_handlers/_observation.py post_model_switch): a Claude model
/// switch writes its `to_model` as the session's model. FAIL at RED: the door's handlers send
/// PostModelSwitch to the unbound rest, which writes nothing.
#[test]
fn a_post_model_switch_writes_the_session_model() -> Result<()> {
    let hub = live_hub("claude")?;
    let delivery = claude(
        &hub,
        "post-model-switch",
        "PostModelSwitch",
        json!({"from_model": "fixture-model-before", "to_model": "fixture-model-b7a"}),
    );

    let (outcome, logs) = logged(&hub, pass(), &delivery)?;

    assert!(outcome.is_ok(), "the door answers: {outcome:?}");
    assert_eq!(
        stored_model(&hub)?.as_deref(),
        Some("fixture-model-b7a"),
        "{:?}",
        logs.lines()
    );
    Ok(())
}

/// B7b (MO1; py _observation.py before_model, record_reported_model): a model request writes
/// its reported model as the session's model. Only the BeforeModel case has a door producer
/// (AGY, a later invocation); no adapter sends AfterModel (see the module note). FAIL at RED:
/// BeforeModel reaches the unbound rest.
#[test]
fn before_and_after_model_write_the_reported_model() -> Result<()> {
    let hub = live_hub("agy")?;
    let delivery = agy_later_invocation(&hub, "fixture-model-b7b");

    let (outcome, logs) = logged(&hub, pass(), &delivery)?;

    assert!(outcome.is_ok(), "the door answers: {outcome:?}");
    assert_eq!(
        stored_model(&hub)?.as_deref(),
        Some("fixture-model-b7b"),
        "BeforeModel: {:?}",
        logs.lines()
    );
    Ok(())
}

/// B7d (py _observation.py, the neutral handlers and their `_observe` call; composer.rs:105-126):
/// every observation event a Claude hook carries runs its handler exactly once, and the handler
/// observes the event under its own name. One case per event. FAIL at RED: none is observed.
#[test]
fn every_observation_event_runs_its_handler_once() -> Result<()> {
    let hub = live_hub("claude")?;
    let cases: [(&'static str, &str, &str, Value); 18] = [
        ("setup", "Setup", "SETUP", json!({})),
        (
            "user-prompt-expansion",
            "UserPromptExpansion",
            "USER_PROMPT_EXPANSION",
            json!({"prompt": "/fixture"}),
        ),
        (
            "post-tool-batch",
            "PostToolBatch",
            "POST_TOOL_BATCH",
            json!({}),
        ),
        (
            "message-display",
            "MessageDisplay",
            "MESSAGE_DISPLAY",
            json!({"message": "fixture"}),
        ),
        (
            "directory-added",
            "DirectoryAdded",
            "DIRECTORY_ADDED",
            json!({"directory": "/fixture/added"}),
        ),
        (
            "pre-model-switch",
            "PreModelSwitch",
            "PRE_MODEL_SWITCH",
            json!({"from_model": "fixture-a", "to_model": "fixture-b"}),
        ),
        (
            "task-created",
            "TaskCreated",
            "TASK_CREATED",
            json!({"task_id": "fixture-task"}),
        ),
        (
            "task-completed",
            "TaskCompleted",
            "TASK_COMPLETED",
            json!({"task_id": "fixture-task"}),
        ),
        ("teammate-idle", "TeammateIdle", "TEAMMATE_IDLE", json!({})),
        (
            "instructions-loaded",
            "InstructionsLoaded",
            "INSTRUCTIONS_LOADED",
            json!({}),
        ),
        ("config-change", "ConfigChange", "CONFIG_CHANGE", json!({})),
        (
            "cwd-changed",
            "CwdChanged",
            "CWD_CHANGED",
            json!({"new_cwd": "/fixture/next"}),
        ),
        (
            "file-changed",
            "FileChanged",
            "FILE_CHANGED",
            json!({"file_path": "/fixture/file"}),
        ),
        ("elicitation", "Elicitation", "ELICITATION", json!({})),
        (
            "elicitation-result",
            "ElicitationResult",
            "ELICITATION_RESULT",
            json!({}),
        ),
        (
            "notification",
            "Notification",
            "NOTIFICATION",
            json!({"notification_type": "info", "message": "fixture"}),
        ),
        (
            "permission-request",
            "PermissionRequest",
            "PERMISSION_REQUEST",
            json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}),
        ),
        (
            "permission-denied",
            "PermissionDenied",
            "PERMISSION_DENIED",
            json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}),
        ),
    ];

    for (hook_type, alias, name, fields) in cases {
        let delivery = claude(&hub, hook_type, alias, fields);
        let (outcome, logs) = logged(&hub, pass(), &delivery)?;
        assert!(
            outcome.is_ok(),
            "{hook_type}: the door answers: {outcome:?}"
        );
        let lines = observed(&logs);
        assert_eq!(
            lines.len(),
            1,
            "{hook_type}: one handler run: {:?}",
            logs.lines()
        );
        assert!(
            lines.iter().all(|line| line.contains(name)),
            "{hook_type}: observed as {name}: {lines:?}"
        );
    }
    Ok(())
}

/// B7e (#26948; py _observation.py permission_denied, `_settle_denied_call`): a denial ends the
/// claim the denied call took, restoring the operation it continued, once. A second copy of the
/// same denial changes nothing. FAIL at RED: PermissionDenied reaches the unbound rest and the
/// pending claim stays.
#[test]
fn a_permission_denied_settles_the_denied_call_once() -> Result<()> {
    let hub = live_hub("claude")?;
    let merge = json!({
        "call_id": "toolu_merge", "identity": "merge-identity", "started_at": 1.5, "hashes": {},
    });
    let pending = json!({
        "call_id": DENIED, "pending": true, "started_at": 2.5, "before": null,
        "before_hashes": {}, "continuing": true, "previous": merge,
    });
    hub.variables(
        SESSION,
        &json!({"git_operation_ownership": {ROOT: pending}}),
    )?;
    let denial = claude(
        &hub,
        "permission-denied",
        "PermissionDenied",
        json!({
            "tool_name": "Bash",
            "tool_input": {"command": "git merge topic"},
            "tool_use_id": DENIED,
            "reason": "denied",
        }),
    );

    for attempt in ["first", "repeat"] {
        let (outcome, logs) = logged(&hub, pass(), &denial)?;
        assert!(outcome.is_ok(), "{attempt}: the door answers: {outcome:?}");
        assert_eq!(
            claims(&hub)?,
            json!({ROOT: merge}),
            "{attempt}: the denied call's claim is settled: {:?}",
            logs.lines()
        );
    }
    Ok(())
}

/// B7f (M5; py adapters/capabilities.py CODEX_EVENT_MAP `PostModelRequest`, retired in the
/// native Codex table): a Codex model request report is not an event the door handles. It
/// writes no model and observes nothing. PASS at RED, and after the arm binds.
#[test]
fn a_codex_post_model_request_has_no_effect() -> Result<()> {
    let hub = live_hub("codex")?;
    let built: Built = Arc::default();
    let parts = Parts {
        codex: Some(codex_port(&built)),
        ..pass()
    };
    let delivery = Delivery::claude(
        "PostModelRequest",
        EpochScope::Local,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "PostModelRequest",
            "model": "fixture-model-b7f",
            "status": "failed",
        }),
    )
    .header(SESSION)
    .source("codex");

    let (_outcome, logs) = logged(&hub, parts, &delivery)?;

    assert_eq!(stored_model(&hub)?, None, "{:?}", logs.lines());
    assert!(observed(&logs).is_empty(), "{:?}", logs.lines());
    Ok(())
}

/// The canonical model of the synthetic catalog row, and the alias that names it.
const CANONICAL: &str = "synthetic-model-1";
const ALIAS: &str = "synth";

/// `hub` with one catalog row for `provider` (a source wire value): `CANONICAL`, aliased `ALIAS`.
/// The row lives in this hub's own database.
fn catalog_hub(provider: &str) -> Result<Hub> {
    let hub = live_hub(provider)?;
    seed_catalog(&hub, provider)?;
    Ok(hub)
}

/// Inserts the synthetic catalog row for `provider` into `hub`'s database.
fn seed_catalog(hub: &Hub, provider: &str) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO provider_model_capabilities
             (provider, canonical_model, display_name, aliases, generation, provenance)
         VALUES ($1, $2, 'Synthetic', jsonb_build_array($3::text), 1, '{}')",
        &[&provider, &CANONICAL, &ALIAS],
    )?;
    Ok(())
}

/// Pair 5298 (py _model_observation.py:33-42 reported_model): a model switch that reports an
/// alias stores the source catalog's canonical model. FAIL at RED: the observation arm's
/// resolver is unbound, and the alias holds no hyphen, so nothing is stored.
#[test]
fn a_model_switch_alias_stores_the_catalog_model() -> Result<()> {
    let hub = catalog_hub("claude")?;
    let delivery = claude(
        &hub,
        "post-model-switch",
        "PostModelSwitch",
        json!({"from_model": "fixture-model-before", "to_model": ALIAS}),
    );

    let (outcome, logs) = logged(&hub, pass(), &delivery)?;

    assert!(outcome.is_ok(), "the door answers: {outcome:?}");
    assert_eq!(
        stored_model(&hub)?.as_deref(),
        Some(CANONICAL),
        "{:?}",
        logs.lines()
    );
    Ok(())
}

/// Pair 5298 (py _observation.py before_model through reported_model): a later AGY invocation,
/// which AGY reports as BeforeModel, resolves its alias the same way. FAIL at RED, as above.
#[test]
fn a_later_agy_invocation_alias_stores_the_catalog_model() -> Result<()> {
    let hub = catalog_hub("agy")?;
    let delivery = agy_later_invocation(&hub, ALIAS);

    let (outcome, logs) = logged(&hub, pass(), &delivery)?;

    assert!(outcome.is_ok(), "the door answers: {outcome:?}");
    assert_eq!(
        stored_model(&hub)?.as_deref(),
        Some(CANONICAL),
        "{:?}",
        logs.lines()
    );
    Ok(())
}

/// Pair 5298 guard (py _model_observation.py:40-42): a name the catalog does not know and that
/// holds no hyphen is no model id, so the session keeps the model it had. PASS at RED and after.
#[test]
fn a_model_switch_to_an_unknown_alias_keeps_the_stored_model() -> Result<()> {
    let hub = catalog_hub("claude")?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET model = 'fixture-model-before' WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    let delivery = claude(
        &hub,
        "post-model-switch",
        "PostModelSwitch",
        json!({"from_model": "fixture-model-before", "to_model": "default"}),
    );

    let (outcome, logs) = logged(&hub, pass(), &delivery)?;

    assert!(outcome.is_ok(), "the door answers: {outcome:?}");
    assert_eq!(
        stored_model(&hub)?.as_deref(),
        Some("fixture-model-before"),
        "{:?}",
        logs.lines()
    );
    Ok(())
}

/// Pair 5299 guard G1 (py reported_model resolves against the session's own source): an alias
/// that only another provider's catalog knows is no model for an AGY session, so the session
/// keeps the model it had.
#[test]
fn an_alias_from_another_providers_catalog_keeps_the_stored_model() -> Result<()> {
    let hub = live_hub("agy")?;
    seed_catalog(&hub, "claude")?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET model = 'fixture-model-before' WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    let delivery = agy_later_invocation(&hub, ALIAS);

    let (outcome, logs) = logged(&hub, pass(), &delivery)?;

    assert!(outcome.is_ok(), "the door answers: {outcome:?}");
    assert_eq!(
        stored_model(&hub)?.as_deref(),
        Some("fixture-model-before"),
        "{:?}",
        logs.lines()
    );
    Ok(())
}
