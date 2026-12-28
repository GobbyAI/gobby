use std::sync::Arc;

use anyhow::Result;
use gobby_comms::attachment_send::operator::{
    DirectoryCall, InstalledAgent, OperatorDirectory, OperatorIdentity,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::send::surfaces::SendTools;
use gobby_core::admission::verify_run_fact;
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::fixtures::{Rig, WAIT};
use super::report;

const SERVER: &str = "gobby-communications";
const PROJECT: &str = "7c1d2e3f-0000-4000-8000-0000000000c3";
const MISSING: &str = "pair2-channel-does-not-exist";

pub(super) fn seat(session: Uuid) -> ToolContext {
    let session_id = session.to_string();
    ToolContext {
        session_id: Some(session_id.clone()),
        project_id: Some(PROJECT.into()),
        caller: Some(ToolCaller::Session {
            session_id,
            user_id: None,
            project_id: PROJECT.into(),
        }),
        ..ToolContext::default()
    }
}

pub(super) fn daemon(session: Uuid) -> ToolContext {
    ToolContext {
        caller: Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
        ..seat(session)
    }
}

#[derive(Default)]
struct Directory {
    channels: Vec<ChannelConfig>,
    installed: Option<InstalledAgent>,
    attached: Option<Uuid>,
}

impl OperatorDirectory for Directory {
    fn caller_project<'a>(&'a self, _: &'a str) -> DirectoryCall<'a, Option<String>> {
        Box::pin(async { Ok(Some(PROJECT.into())) })
    }

    fn agent_type<'a>(&'a self, _: &'a str) -> DirectoryCall<'a, Option<Value>> {
        Box::pin(async { Ok(Some(json!("synthetic-send-caller"))) })
    }

    fn installed_agent<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> DirectoryCall<'a, Option<InstalledAgent>> {
        Box::pin(async { Ok(self.installed) })
    }

    fn channels(&self) -> DirectoryCall<'_, Vec<ChannelConfig>> {
        Box::pin(async { Ok(self.channels.clone()) })
    }

    fn active_channel<'a>(&'a self, name: &'a str) -> DirectoryCall<'a, Option<ChannelConfig>> {
        Box::pin(async move {
            Ok(self
                .channels
                .iter()
                .find(|channel| channel.name == name)
                .cloned())
        })
    }

    fn identity<'a>(&'a self, _: Uuid, _: &'a str) -> DirectoryCall<'a, Option<OperatorIdentity>> {
        Box::pin(async {
            Ok(Some(OperatorIdentity {
                id: Uuid::from_u128(42),
                metadata: chat_metadata(),
            }))
        })
    }

    fn attached_session<'a>(&'a self, _: Uuid, _: &'a str) -> DirectoryCall<'a, Option<Uuid>> {
        Box::pin(async { Ok(self.attached) })
    }
}

fn chat_metadata() -> Map<String, Value> {
    Map::from_iter([("telegram_dm_conversation_id".into(), json!("42"))])
}

fn tools(rig: &Rig, directory: Directory) -> Result<ToolRegistry> {
    Ok(ToolRegistry::new(vec![Box::new(SendTools::new(
        rig.pool.clone(),
        Arc::new(rig.sender.clone()),
        Arc::new(directory),
    ))])?)
}

pub(super) async fn call(
    tools: &ToolRegistry,
    tool: &str,
    context: ToolContext,
    arguments: Value,
) -> Result<Value> {
    tools
        .call(SERVER, tool, context, arguments)
        .await
        .map_err(|error| anyhow::anyhow!("{tool} failed: {error:?}"))
}

async fn operator_channel(rig: &Rig, name: &str) -> Result<ChannelConfig> {
    rig.channel(
        name,
        "telegram",
        json!({"operator_project_id": PROJECT, "allow_from": ["7"], "default_destination": "42"}),
    )
    .await
}

async fn pipeline_step(
    rig: &Rig,
    parent: Option<Uuid>,
    grant: bool,
) -> Result<(Uuid, ToolContext)> {
    let run = Uuid::new_v4();
    let project = Uuid::parse_str(PROJECT)?;
    let db = rig.pool.get().await?;
    db.execute(
        "INSERT INTO pipeline_executions
         (id, pipeline_name, project_id, status, session_id, parent_execution_id, definition_json)
         VALUES ($1, 'synthetic-report-send', $2, 'running', $3, $4, $5)",
        &[
            &run,
            &project,
            &rig.session,
            &parent,
            &json!({"operator_messaging": grant}),
        ],
    )
    .await?;
    let step: i64 = db
        .query_one(
            "INSERT INTO step_executions (execution_id, step_id, status)
             VALUES ($1, 'synthetic-send', 'running') RETURNING id::bigint",
            &[&run],
        )
        .await?
        .get(0);
    drop(db);
    let fact = verify_run_fact(&rig.pool, &run.to_string(), step, PROJECT)
        .await?
        .ok_or_else(|| anyhow::anyhow!("synthetic pipeline step was not verified"))?;
    let mut context = daemon(rig.session);
    context.caller = Some(ToolCaller::DaemonOwned {
        launcher: LauncherScope::unbound().with_run_fact(fact),
    });
    Ok((run, context))
}

#[tokio::test]
async fn daemon_text_admits_only_a_running_granted_step_and_a_non_operator_channel() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let project = Uuid::parse_str(PROJECT)?;
    let db = rig.pool.get().await?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'report-text-project')",
        &[&project],
    )
    .await?;
    db.execute(
        "UPDATE sessions SET project_id = $1, last_activity = now() WHERE id = $2",
        &[&project, &rig.session],
    )
    .await?;
    drop(db);
    let operator = operator_channel(&rig, "report-text-operator").await?;
    let ordinary = rig
        .channel(
            "report-text-ordinary",
            "telegram",
            json!({"default_destination": "42"}),
        )
        .await?;
    let directory = Directory {
        channels: vec![operator.clone(), ordinary.clone()],
        ..Directory::default()
    };
    let tools = tools(&rig, directory)?;
    let (parent, admitted) = pipeline_step(&rig, None, true).await?;
    let (_, nested) = pipeline_step(&rig, Some(parent), false).await?;
    let (stopped, stale) = pipeline_step(&rig, None, true).await?;
    rig.pool
        .get()
        .await?
        .execute(
            "UPDATE pipeline_executions SET status = 'cancelled' WHERE id = $1",
            &[&stopped],
        )
        .await?;
    for (tool, caller, channel) in [
        ("send_message", daemon(rig.session), &ordinary),
        ("send_message", stale, &ordinary),
        ("send_message", nested.clone(), &ordinary),
        ("send_message", admitted.clone(), &operator),
        ("send_message", nested.clone(), &operator),
        ("send_operator_message", admitted.clone(), &operator),
        ("send_operator_message", nested, &operator),
    ] {
        let answer = call(
            &tools,
            tool,
            caller,
            json!({"channel": channel.name, "content": "refuse daemon call"}),
        )
        .await?;
        assert_eq!(answer["success"], false, "{tool}: {answer}");
    }
    assert!(rig.messages(&operator).await?.is_empty());
    assert!(rig.messages(&ordinary).await?.is_empty());
    assert_eq!(rig.peer.count(), 0);

    let answer = call(
        &tools,
        "send_message",
        admitted,
        json!({"channel": ordinary.name, "content": "allowed daemon call"}),
    )
    .await?;
    assert!(answer["message_id"].is_string(), "{answer}");
    let stored = rig.message(&ordinary).await?;
    assert_eq!(answer, json!({"message_id": stored["id"], "error": null}));
    assert_eq!(stored["session_id"], json!(rig.session));
    assert_eq!(rig.peer.count(), 1);
    Ok(())
}

#[tokio::test]
async fn send_message_uses_the_calling_session_and_named_metadata() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let plain = operator_channel(&rig, "plain-text").await?;
    let keyboard = operator_channel(&rig, "keyboard-text").await?;
    let tools = tools(&rig, Directory::default())?;
    let answer = call(
        &tools,
        "send_message",
        seat(rig.session),
        json!({"channel": plain.name, "content": "implicit sender"}),
    )
    .await?;
    assert!(answer.get("message_id").is_some(), "{answer}");
    let plain_row = rig.message(&plain).await?;
    assert_eq!(
        answer,
        json!({"message_id": plain_row["id"], "error": null})
    );
    assert_eq!(plain_row["session_id"], json!(rig.session));
    assert!(
        plain_row["metadata_json"]
            .get("callback_project_id")
            .is_none()
    );

    let keys = json!([[{"text": "Yes", "value": "yes"}]]);
    let preview = json!({"is_disabled": true});
    let answer = call(
        &tools,
        "send_message",
        seat(rig.session),
        json!({
            "channel": keyboard.name,
            "content": "explicit sender",
            "session_id": rig.session,
            "content_type": "text/markdown",
            "thread_id": "123",
            "inline_keyboard": keys,
            "callback_ttl_seconds": 90,
            "link_preview_options": preview,
        }),
    )
    .await?;
    let row = rig.message(&keyboard).await?;
    assert_eq!(answer, json!({"message_id": row["id"], "error": null}));
    assert_eq!(row["session_id"], json!(rig.session));
    assert_eq!(row["content_type"], "text");
    assert_eq!(row["platform_thread_id"], "123");
    for (key, value) in [
        ("content_type", json!("text/markdown")),
        ("inline_keyboard", keys),
        ("callback_ttl_seconds", json!(90)),
        ("link_preview_options", preview),
        ("callback_project_id", json!(PROJECT)),
    ] {
        assert_eq!(row["metadata_json"][key], value, "{key}");
    }
    assert_eq!(rig.peer.count(), 2);
    Ok(())
}

#[tokio::test]
async fn send_message_refuses_a_foreign_session_and_daemon_free_text() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = operator_channel(&rig, "refused-text").await?;
    let foreign = Uuid::new_v4();
    rig.pool
        .get()
        .await?
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             SELECT $1, $1::uuid::text, machine_id, source, project_id, status
             FROM sessions WHERE id = $2",
            &[&foreign, &rig.session],
        )
        .await?;
    let tools = tools(&rig, Directory::default())?;
    let mut wrong = Vec::new();
    for (context, arguments, expected) in [
        (
            seat(rig.session),
            json!({"channel": channel.name, "content": "foreign", "session_id": foreign}),
            json!({
                "success": false,
                "error": "Outbound session_id must identify the authenticated calling session",
                "error_type": "ValueError",
            }),
        ),
        (
            daemon(rig.session),
            json!({"channel": channel.name, "content": "daemon free text"}),
            json!({
                "success": false,
                "code": "forbidden",
                "error": "Daemon-run steps may send only operator attachments",
            }),
        ),
        (
            seat(rig.session),
            json!({"channel": MISSING, "content": "unknown channel"}),
            json!({
                "success": false,
                "error": format!("Channel '{MISSING}' not found or not active"),
                "error_type": "ChannelNotFoundError",
            }),
        ),
        (
            seat(rig.session),
            json!({
                "channel": channel.name,
                "content": "invalid callback lifetime",
                "inline_keyboard": [[{"text": "Yes", "value": "yes"}]],
                "callback_ttl_seconds": 0,
            }),
            json!({
                "success": false,
                "error": "Telegram callback_ttl_seconds must be between 1 and 3600 (got 0)",
                "error_type": "ValueError",
            }),
        ),
    ] {
        let actual = call(&tools, "send_message", context, arguments).await?;
        if actual != expected {
            wrong.push(format!("expected {expected}, got {actual}"));
        }
    }
    assert!(rig.messages(&channel).await?.is_empty());
    assert_eq!(rig.peer.count(), 0);
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn operator_sends_need_a_grant_but_conversation_discovery_does_not() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = operator_channel(&rig, "operator-tool").await?;
    let directory = Directory {
        channels: vec![channel.clone()],
        installed: Some(InstalledAgent {
            enabled: true,
            operator_messaging: false,
            communications_admin: false,
        }),
        attached: Some(rig.session),
    };
    let tools = tools(&rig, directory)?;
    let arguments = json!({"channel": channel.name, "content": "synthetic operator note"});
    let mut wrong = Vec::new();
    for (context, expected) in [
        (
            ToolContext::default(),
            json!({"success": false, "error": "Operator messaging requires a registered caller"}),
        ),
        (
            seat(rig.session),
            json!({"success": false, "error": "Caller is not permitted to message the operator on this channel"}),
        ),
        (
            daemon(rig.session),
            json!({"success": false, "code": "forbidden", "error": "Daemon-run steps may send only operator attachments"}),
        ),
    ] {
        let actual = call(&tools, "send_operator_message", context, arguments.clone()).await?;
        if actual != expected {
            wrong.push(format!("expected {expected}, got {actual}"));
        }
    }
    let expected = json!({
        "channel": channel.name,
        "conversation_id": "dm:42",
        "identity_id": Uuid::from_u128(42),
        "session_id": rig.session,
    });
    for context in [seat(rig.session), daemon(rig.session)] {
        let actual = call(
            &tools,
            "resolve_operator_conversation",
            context,
            json!({"channel": channel.name}),
        )
        .await?;
        if actual != expected {
            wrong.push(format!("expected {expected}, got {actual}"));
        }
    }
    let unknown = call(
        &tools,
        "resolve_operator_conversation",
        seat(rig.session),
        json!({"channel": MISSING}),
    )
    .await?;
    if unknown != json!({"success": false, "error": "An active Telegram channel is required"}) {
        wrong.push(format!(
            "expected the inactive channel refusal, got {unknown}"
        ));
    }
    assert!(rig.messages(&channel).await?.is_empty());
    assert_eq!(rig.peer.count(), 0);
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn an_installed_operator_grant_sends_to_the_enrolled_dm() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = operator_channel(&rig, "operator-send").await?;
    let tools = tools(
        &rig,
        Directory {
            channels: vec![channel.clone()],
            installed: Some(InstalledAgent {
                enabled: true,
                operator_messaging: true,
                communications_admin: false,
            }),
            ..Directory::default()
        },
    )?;
    let answer = call(
        &tools,
        "send_operator_message",
        seat(rig.session),
        json!({"channel": channel.name, "content": "synthetic operator note"}),
    )
    .await?;
    assert!(answer.get("message_id").is_some(), "{answer}");
    let row = rig.message(&channel).await?;
    assert_eq!(answer, json!({"message_id": row["id"], "error": null}));
    assert_eq!(row["content_type"], "text");
    assert_eq!(row["session_id"], json!(rig.session));
    assert_eq!(row["metadata_json"]["content_type"], "text/markdown");
    assert_eq!(row["metadata_json"]["platform_destination"], "42");
    assert_eq!(rig.peer.count(), 1);
    Ok(())
}

#[tokio::test]
async fn operator_sends_require_an_enabled_definition_and_one_bound_channel() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = operator_channel(&rig, "unique-operator").await?;
    let other = operator_channel(&rig, "second-operator").await?;
    let enabled = Some(InstalledAgent {
        enabled: true,
        operator_messaging: true,
        communications_admin: false,
    });
    let disabled = Some(InstalledAgent {
        enabled: false,
        operator_messaging: true,
        communications_admin: false,
    });
    let grant_error = "Caller is not permitted to message the operator";
    let channel_error = "Operator messaging requires exactly one project-bound Telegram channel";
    let mut wrong = Vec::new();
    for (installed, channels, requested, expected) in [
        (
            None,
            vec![channel.clone()],
            channel.name.as_str(),
            grant_error,
        ),
        (
            disabled,
            vec![channel.clone()],
            channel.name.as_str(),
            grant_error,
        ),
        (enabled, vec![], channel.name.as_str(), channel_error),
        (
            enabled,
            vec![channel.clone(), other.clone()],
            channel.name.as_str(),
            channel_error,
        ),
        (
            enabled,
            vec![channel.clone()],
            other.name.as_str(),
            "Caller is not permitted to message the operator on this channel",
        ),
    ] {
        let tools = tools(
            &rig,
            Directory {
                channels,
                installed,
                attached: None,
            },
        )?;
        let response = call(
            &tools,
            "send_operator_message",
            seat(rig.session),
            json!({"channel": requested, "content": "witness"}),
        )
        .await?;
        if response != json!({"success": false, "error": expected}) {
            wrong.push(format!("expected {expected}, got {response}"));
        }
    }
    assert!(rig.messages(&channel).await?.is_empty());
    assert!(rig.messages(&other).await?.is_empty());
    assert_eq!(rig.peer.count(), 0);
    report(&wrong);
    Ok(())
}

#[tokio::test]
async fn proactive_send_passes_the_conversation_without_a_sender_session() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let channel = rig.channel("proactive-tool", "teams", json!({})).await?;
    let tools = tools(&rig, Directory::default())?;
    let response = call(
        &tools,
        "send_proactive_message",
        seat(rig.session),
        json!({"channel": channel.name, "conversation_id": "fixture-conversation", "content": "hello"}),
    )
    .await?;
    assert_eq!(response["status"], "sent", "{response}");
    let row = rig.message(&channel).await?;
    assert_eq!(row["session_id"], Value::Null);
    assert_eq!(
        row["metadata_json"]["platform_destination"],
        "fixture-conversation"
    );
    assert_eq!(response["message_id"], row["id"]);
    assert_eq!(response["platform_message_id"], row["platform_message_id"]);
    assert_eq!(response["error"], Value::Null);
    assert_eq!(rig.peer.count(), 1);
    Ok(())
}

#[tokio::test]
async fn proactive_unknown_channel_and_unsupported_delivery_keep_python_answers() -> Result<()> {
    let rig = Rig::open(WAIT).await?;
    let slack = rig
        .channel("proactive-unsupported", "slack", json!({}))
        .await?;
    let tools = tools(&rig, Directory::default())?;
    let mut wrong = Vec::new();
    for (channel, error) in [
        (
            MISSING,
            format!("Channel '{MISSING}' not found or not active"),
        ),
        (
            slack.name.as_str(),
            format!(
                "Channel '{}' does not support proactive messaging",
                slack.name
            ),
        ),
    ] {
        let response = call(
            &tools,
            "send_proactive_message",
            seat(rig.session),
            json!({"channel": channel, "conversation_id": "fixture-conversation", "content": "witness"}),
        )
        .await?;
        if response != json!({"success": false, "error": error}) {
            wrong.push(format!("expected {error}, got {response}"));
        }
    }
    assert_eq!(rig.peer.count(), 0);
    report(&wrong);
    let row = rig.message(&slack).await?;
    assert_eq!(row["status"], "failed");
    assert_eq!(row["session_id"], Value::Null);
    Ok(())
}
