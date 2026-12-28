//! Rows for the hold-open lane (L10, #26908), through `Lanes::build(..).hold_open()`.
//!
//! Python: src/gobby/servers/routes/mcp/hooks.py:607-646, hook_hold_open.py:29-209,
//! hook_responses.py:193-251 and tool_approvals.py. The policy itself is pinned in gsessions
//! `approval_policy`; these rows pin what the lane feeds it and what it does with the answer.
//!
//! With no Interactions bound (Python's missing `pending_interaction_manager`), a web-chat
//! delivery keeps its translated answer before any auto-allow (hook_hold_open.py:114-116), so no
//! rule approves and nothing errors. The bound rows use a double that records every call. The
//! store, the browser frame and the Telegram question behind the real Interactions are pinned
//! with their owner, `crate::hold_open_interactions`.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::project_metadata;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::lanes::{
    HoldAdmission, HoldInput, Interactions, LaneHandles, Lanes,
};
use gobby_daemon::front_door::hook_runtime::hold_open::{Hook, Interaction};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const GLOBAL_RULES_KEY: &str = "tool_approvals.global_rules";

fn handles(
    hub: &Hub,
    config: ConfigEpoch,
    hold_open_interactions: Option<Arc<dyn Interactions>>,
) -> Result<LaneHandles> {
    let (_publisher, config) = config_channel(config);
    let broker = BroadcastBroker::default();
    Ok(LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        pool: Arc::clone(&hub.pool),
        home: hub.home.clone(),
        user_home: hub.home.clone(),
        hub: uuid(HUB)?,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(broker.clone())),
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        transcripts: Arc::new(hub.transcripts.clone()),
        stop: StopControl::new().0,
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&hub.pool),
            || (Utc::now(), Instant::now()),
            |_| Box::pin(async {}),
        )),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions,
        broker,
    })
}

/// A published epoch whose only active value is the global approval rules.
fn global_rules(rules: Value) -> ConfigEpoch {
    let mut values = Map::new();
    values.insert(GLOBAL_RULES_KEY.to_owned(), rules);
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// The fixture session, as `session_type` and `approved_tools_json` give it.
fn session(hub: &Hub, session_type: &str, approved: Option<Value>) -> Result<SessionRow> {
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    restyle(hub, session_type, approved)
}

/// The inserted fixture session, rewritten to `session_type` and `approved_tools_json`.
fn restyle(hub: &Hub, session_type: &str, approved: Option<Value>) -> Result<SessionRow> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET session_type = $2, approved_tools_json = $3
         WHERE id = $1::text::uuid",
        &[&SESSION, &session_type, &approved],
    )?;
    let sink: StatusSink = Arc::new(|_| panic!("a read must not dispatch session effects"));
    let row = runtime()?.block_on(async {
        HookRows::new(&hub.pool, &sink, None, uuid(HUB)?)
            .get(uuid(SESSION)?)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))
    })?;
    row.ok_or_else(|| anyhow::anyhow!("fixture session row"))
}

/// The hub checkout of the fixture project, whose `.gobby/project.json` carries `allow`.
fn project_rules(hub: &Hub, allow: &[&str]) -> Result<()> {
    std::fs::write(
        std::path::Path::new(&hub.project_dir).join(".gobby/project.json"),
        json!({"id": PROJECT, "name": "hook-execution-hub", "tool_approvals": {"allow": allow}})
            .to_string(),
    )?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &hub.project_dir],
    )?;
    Ok(())
}

/// A provider grammar for the rows: the decision lands in `hookSpecificOutput`.
fn translate(response: HookResponse) -> Map<String, Value> {
    let decision = match response.decision {
        HookDecision::Allow => "allow",
        _ => "deny",
    };
    let mut output = Map::new();
    output.insert("permissionDecision".to_owned(), json!(decision));
    if let Some(reason) = response.reason {
        output.insert("permissionDecisionReason".to_owned(), json!(reason));
    }
    let mut map = Map::new();
    map.insert("hookSpecificOutput".to_owned(), Value::Object(output));
    map
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        panic!("an object");
    };
    map
}

/// The adapter's translated allow, carrying context the hold must keep.
fn translated_allow() -> Map<String, Value> {
    object(json!({
        "continue": true,
        "hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": "kept"},
    }))
}

struct Call<'a> {
    scope: EpochScope,
    session: Option<&'a SessionRow>,
    hook_type: &'a str,
    source: &'a str,
    payload: Value,
    result: Map<String, Value>,
}

fn web_tool<'a>(row: &'a SessionRow, name: &str, arguments: Value) -> Call<'a> {
    Call {
        scope: EpochScope::Local,
        session: Some(row),
        hook_type: "PreToolUse",
        source: "claude",
        payload: json!({"input_data": {"tool_name": name, "arguments": arguments}}),
        result: translated_allow(),
    }
}

/// The lane's answer, or its error, for one call with no Interactions bound.
fn hold(hub: &Hub, config: ConfigEpoch, call: Call<'_>) -> Result<Result<Option<Value>>> {
    hold_with(hub, config, None, call)
}

/// The lane's answer, or its error, for one call.
fn hold_with(
    hub: &Hub,
    config: ConfigEpoch,
    interactions: Option<Arc<dyn Interactions>>,
    call: Call<'_>,
) -> Result<Result<Option<Value>>> {
    let lanes = Lanes::build(handles(hub, config, interactions)?, None);
    let held = runtime()?.block_on(lanes.hold_open().hold(HoldInput {
        scope: &call.scope,
        session: call.session,
        hook_type: call.hook_type,
        source: call.source,
        payload: &call.payload,
        result: &call.result,
        authority: None,
        write_timeout: std::time::Duration::from_secs(26),
        translate: &translate,
    }));
    Ok(held.map(|held| held.map(Value::Object)))
}

/// Pin: a rule or adapter denial is final. The hold is never reached, so an approval can never
/// replace it (hooks.py:620-622, hook_responses.py:229-251).
#[test]
fn a_denial_is_never_overwritten_by_an_approval() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", Some(json!(["tool:Edit"])))?;
    for denied in [
        json!({"continue": false}),
        json!({"decision": "block"}),
        json!({"decision": "DENY"}),
        json!({"permissionDecision": "Deny"}),
        json!({"hookSpecificOutput": {"decision": {"behavior": "deny"}}}),
        json!({"hookSpecificOutput": {"permissionDecision": "deny", "reason": "rule"}}),
    ] {
        for hook_type in ["PreToolUse", "PermissionRequest", "AskUserQuestion"] {
            let call = Call {
                result: object(denied.clone()),
                hook_type,
                ..web_tool(&row, "Edit", json!({"file_path": "/x"}))
            };
            let held = hold(&hub, ConfigEpoch::unpublished(), call)?;
            assert_eq!(held?, None, "{hook_type} {denied}");
        }
    }
    Ok(())
}

/// Without Interactions, Python returns before the auto-allow (hook_hold_open.py:113-115), so
/// every local web-chat delivery keeps its translated answer. That covers a session-approved
/// tool (legacy key), project rules at the trusted hub checkout (never the payload cwd), the
/// global defaults, published global rules, the built-in exemptions and a tool that needs a
/// human. None of them approves and none errors.
#[test]
fn without_interactions_every_web_chat_case_keeps_its_answer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    project_rules(&hub, &["tool:Ed*"])?;
    session(&hub, "web_chat", None)?;
    let cases: [(Option<Value>, ConfigEpoch, &str, Value); 9] = [
        (
            Some(json!(["Edit"])),
            ConfigEpoch::unpublished(),
            "Edit",
            json!({"file_path": "/x"}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "Edit",
            json!({"file_path": "/x"}),
        ),
        (None, ConfigEpoch::unpublished(), "Read", json!({})),
        (None, global_rules(json!(["tool:Wr*"])), "Write", json!({})),
        (
            None,
            ConfigEpoch::unpublished(),
            "mcp__gobby__call_tool",
            json!({"server_name": "gobby-tasks", "tool_name": "list_tasks"}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "mcp__gobby__list_tools",
            json!({}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "Bash",
            json!({"command": "gcode search hold"}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "Bash",
            json!({"command": "gcode search x > out"}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "mcp__gobby__call_tool",
            json!({"server_name": "acme", "tool_name": "create_issue"}),
        ),
    ];
    for (approved, config, name, arguments) in cases {
        let row = restyle(&hub, "web_chat", approved.clone())?;
        for hook_type in ["PreToolUse", "AskUserQuestion"] {
            let mut call = Call {
                hook_type,
                ..web_tool(&row, name, arguments.clone())
            };
            call.payload["cwd"] = json!("/somewhere/else");
            let held = hold(&hub, config.clone(), call)?;
            assert!(
                matches!(held, Ok(None)),
                "{hook_type} {name} {approved:?}: got {held:?}"
            );
        }
    }
    Ok(())
}

/// Rust-only hardening, with no Python counterpart (Python has no remote epoch): web-chat holds
/// need local admission, so a remote delivery of a held hook kind is refused, even for a tool
/// the session approved and with Interactions absent (hold_open.rs apply).
#[test]
fn web_chat_holds_require_local_admission() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", Some(json!(["tool:Edit"])))?;
    for hook_type in ["PreToolUse", "AskUserQuestion"] {
        let call = Call {
            scope: EpochScope::Remote(Uuid::from_u128(0x10)),
            hook_type,
            ..web_tool(&row, "Edit", json!({"file_path": "/x"}))
        };
        let held = hold(&hub, ConfigEpoch::unpublished(), call)?;
        assert!(held.is_err(), "{hook_type} must be refused, got {held:?}");
    }
    Ok(())
}

/// What the hold leaves alone keeps the translated answer: no session, a terminal session's
/// tool, an unmapped hook type, and web-chat PermissionRequest and PostToolUse
/// (hook_responses.py:193-197, hold_open.rs apply).
#[test]
fn deliveries_outside_the_hold_keep_their_answer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let terminal = session(&hub, "terminal", None)?;
    let call = Call {
        session: None,
        ..web_tool(&terminal, "Edit", json!({"file_path": "/x"}))
    };
    assert_eq!(hold(&hub, ConfigEpoch::unpublished(), call)??, None);
    let call = web_tool(&terminal, "Edit", json!({"file_path": "/x"}));
    assert_eq!(hold(&hub, ConfigEpoch::unpublished(), call)??, None);
    // A terminal AskUserQuestion with no Interactions bound: Python's missing communications
    // manager returns None (hook_hold_open.py:71-76).
    for hook_type in ["PermissionRequest", "PostToolUse"] {
        let call = Call {
            hook_type,
            payload: json!({"input_data": {
                "tool_name": "AskUserQuestion", "tool_use_id": "t1", "tool_input": {"questions": []},
            }}),
            ..web_tool(&terminal, "AskUserQuestion", json!({}))
        };
        let held = hold(&hub, ConfigEpoch::unpublished(), call)??;
        assert_eq!(held, None, "terminal {hook_type}");
    }
    let web = SessionRow {
        session_type: "web_chat".to_owned(),
        ..terminal
    };
    for hook_type in ["SessionStart", "Stop", "PermissionRequest", "PostToolUse"] {
        let call = Call {
            hook_type,
            ..web_tool(&web, "Edit", json!({"file_path": "/x"}))
        };
        let held = hold(&hub, ConfigEpoch::unpublished(), call)??;
        assert_eq!(held, None, "{hook_type}");
    }
    Ok(())
}

/// A bound Interactions that records every call and answers as scripted.
#[derive(Default)]
pub(super) struct Scripted {
    pending: usize,
    /// The answered row, or `None` to refuse the interaction.
    answer: Option<Value>,
    /// The terminal question's hook answer, `Null` for no answer, or `None` to fail.
    terminal: Option<Value>,
    calls: Mutex<Vec<Value>>,
}

impl Scripted {
    fn answering(answer: Value) -> Arc<Self> {
        Arc::new(Self {
            answer: Some(answer),
            ..Self::default()
        })
    }

    fn record(&self, call: Value) {
        self.calls.lock().expect("calls lock").push(call);
    }

    fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.calls.lock().expect("calls lock"))
    }
}

impl Interactions for Scripted {
    fn pending_count(&self, session: Uuid) -> BoxFut<'_, Result<usize>> {
        self.record(json!(["count", session]));
        Box::pin(async { Ok(self.pending) })
    }

    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
        _: Option<&'a gobby_ingress::adapter_execution::InteractionAuthority>,
        _: tokio::time::Instant,
        _: std::time::Duration,
    ) -> BoxFut<'a, Result<Value>> {
        self.record(match interaction {
            Interaction::Tool { name, arguments } => {
                json!(["tool", session, source, name, arguments])
            }
            Interaction::Question { question } => json!(["question", session, source, question]),
        });
        Box::pin(async {
            self.answer
                .clone()
                .ok_or_else(|| anyhow::anyhow!("scripted refusal"))
        })
    }

    fn terminal_question<'a>(
        &'a self,
        session: Uuid,
        hook: Hook,
        call_id: &'a str,
        arguments: &'a Map<String, Value>,
        _: HoldAdmission<'a>,
    ) -> BoxFut<'a, Result<Option<Value>>> {
        self.record(json!([
            "terminal",
            session,
            format!("{hook:?}"),
            call_id,
            arguments
        ]));
        Box::pin(async {
            let answer = self
                .terminal
                .clone()
                .ok_or_else(|| anyhow::anyhow!("scripted refusal"))?;
            Ok((!answer.is_null()).then_some(answer))
        })
    }
}

/// `translated_allow` with the approval merged one level into `hookSpecificOutput`.
fn approved() -> Value {
    json!({
        "continue": true,
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "additionalContext": "kept",
            "permissionDecision": "allow",
        },
    })
}

/// Guard: with Interactions bound and willing to approve, a denial still never reaches them
/// (hooks.py:620-622).
#[test]
fn a_denial_never_reaches_bound_interactions() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", Some(json!(["tool:Edit"])))?;
    let double = Scripted::answering(json!({"decision": "approve"}));
    for hook_type in ["PreToolUse", "PermissionRequest", "AskUserQuestion"] {
        let call = Call {
            result: object(json!({"decision": "block"})),
            hook_type,
            ..web_tool(&row, "Edit", json!({"file_path": "/x"}))
        };
        let held = hold_with(&hub, ConfigEpoch::unpublished(), Some(double.clone()), call)??;
        assert_eq!(held, None, "{hook_type}");
        assert_eq!(double.take(), Vec::<Value>::new(), "{hook_type}");
    }
    Ok(())
}

/// Session rules (a legacy key is normalized), project rules at the trusted hub checkout (never
/// the payload cwd), published and default global rules, and the built-in exemptions approve
/// without an interaction, merged into the translated answer (hook_hold_open.py:147-170,
/// tool_approvals.py:244-297,393-410, hook_responses.py:200-226).
#[test]
fn an_auto_allowed_tool_is_approved_without_an_interaction() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    project_rules(&hub, &["tool:Ed*"])?;
    session(&hub, "web_chat", None)?;
    let unpublished = ConfigEpoch::unpublished;
    let cases: [(Option<Value>, ConfigEpoch, &str, Value); 9] = [
        (Some(json!(["Task"])), unpublished(), "Task", json!({})),
        (None, unpublished(), "Edit", json!({"file_path": "/x"})),
        (None, global_rules(json!(["tool:Wr*"])), "Write", json!({})),
        (None, unpublished(), "Read", json!({})),
        (None, global_rules(json!("tool:Wr*")), "Read", json!({})),
        (None, global_rules(json!({"a": 1})), "Read", json!({})),
        (
            None,
            unpublished(),
            "mcp__gobby__call_tool",
            json!({"server_name": "gobby-tasks", "tool_name": "list_tasks"}),
        ),
        (None, unpublished(), "mcp__gobby__list_tools", json!({})),
        (
            None,
            unpublished(),
            "Bash",
            json!({"command": "gcode search hold"}),
        ),
    ];
    for (rules, config, name, arguments) in cases {
        let row = restyle(&hub, "web_chat", rules)?;
        let mut call = web_tool(&row, name, arguments);
        call.payload["cwd"] = json!("/somewhere/else");
        let double = Arc::new(Scripted::default());
        let held = hold_with(&hub, config, Some(double.clone()), call)??;
        assert_eq!(held, Some(approved()), "{name}");
        assert_eq!(double.take(), Vec::<Value>::new(), "{name}");
    }
    Ok(())
}

fn assert_project_metadata_denies<T>(
    tool: &str,
    prepare: impl FnOnce(&Path) -> Result<T>,
) -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    project_rules(&hub, &[])?;
    let root = Path::new(&hub.project_dir);
    let _prepared = prepare(root)?;
    let row = session(&hub, "web_chat", Some(json!(["tool:Edit"])))?;
    let double = Arc::new(Scripted::default());
    let held = hold_with(
        &hub,
        global_rules(json!(["tool:Edit"])),
        Some(double.clone()),
        web_tool(&row, tool, json!({})),
    )??;
    assert!(
        double.take().is_empty(),
        "metadata refusal creates no interaction"
    );
    assert_eq!(
        held,
        Some(json!({"hookSpecificOutput": {
            "permissionDecision": "deny",
            "permissionDecisionReason": "project_metadata_unavailable",
        }})),
    );
    Ok(())
}

#[test]
fn malformed_project_metadata_denies_an_allowed_tool() -> Result<()> {
    assert_project_metadata_denies("Edit", |root| {
        fs::write(root.join(".gobby/project.json"), "{")?;
        Ok(())
    })
}

#[test]
fn non_object_project_metadata_denies_an_allowed_tool() -> Result<()> {
    assert_project_metadata_denies("Edit", |root| {
        fs::write(root.join(".gobby/project.json"), "[]")?;
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn unreadable_project_metadata_denies_an_allowed_tool() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePermissions(fs::File, fs::Permissions);

    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = self.0.set_permissions(self.1.clone());
        }
    }

    assert_project_metadata_denies("Edit", |root| {
        let file = fs::File::open(root.join(".gobby/project.json"))?;
        let original = file.metadata()?.permissions();
        let restore = RestorePermissions(file, original);
        restore
            .0
            .set_permissions(fs::Permissions::from_mode(0o000))?;
        Ok(restore)
    })
}

#[test]
fn a_project_metadata_lock_deadline_denies_an_allowed_tool() -> Result<()> {
    assert_project_metadata_denies("Edit", |root| {
        Ok(project_metadata::lock(root, Duration::ZERO).expect("hold project metadata lock"))
    })
}

#[cfg(unix)]
#[test]
fn pending_project_metadata_recovery_denies_an_allowed_tool() -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    assert_project_metadata_denies("Edit", |root| {
        let recovery = root.join(".gobby/.project-update-recovery");
        fs::DirBuilder::new().mode(0o700).create(&recovery)?;
        fs::write(recovery.join("pending.json"), "{}")?;
        Ok(())
    })
}

#[test]
fn malformed_project_metadata_denies_a_builtin_exempt_tool() -> Result<()> {
    assert_project_metadata_denies("mcp__gobby__list_tools", |root| {
        fs::write(root.join(".gobby/project.json"), "{")?;
        Ok(())
    })
}

#[test]
fn missing_project_metadata_keeps_session_tool_approval() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    project_rules(&hub, &[])?;
    fs::remove_file(Path::new(&hub.project_dir).join(".gobby/project.json"))?;
    let row = session(&hub, "web_chat", Some(json!(["tool:Edit"])))?;
    let double = Arc::new(Scripted::default());
    let held = hold_with(
        &hub,
        global_rules(json!([])),
        Some(double.clone()),
        web_tool(&row, "Edit", json!({})),
    )??;
    assert_eq!(held, Some(approved()));
    assert!(double.take().is_empty());
    Ok(())
}

/// A published list replaces the default global rules (tool_approvals.py:263-270), so Read then
/// needs a human. A refused interaction is an error, never a silent allow.
#[test]
fn published_global_rules_replace_the_defaults_and_a_refusal_is_an_error() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", None)?;
    let id = uuid(SESSION)?;
    for rules in [json!([]), json!(["tool:Wr*"])] {
        let double = Arc::new(Scripted::default());
        let held = hold_with(
            &hub,
            global_rules(rules.clone()),
            Some(double.clone()),
            web_tool(&row, "Read", json!({})),
        )?;
        assert!(held.is_err(), "{rules}: got {held:?}");
        assert_eq!(
            double.take(),
            [
                json!(["count", id]),
                json!(["tool", id, "claude", "Read", {}])
            ],
            "{rules}"
        );
    }
    Ok(())
}

/// A held tool takes the human's answer: an approval merges into the translated answer, and
/// anything else is the provider's denial alone (hook_hold_open.py:172-195,
/// hook_responses.py:200-226). Every spelling of the hook type holds (hook_responses.py:15-24),
/// and the interaction names the delivery's own source.
#[test]
fn a_held_tool_takes_the_human_answer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", None)?;
    let id = uuid(SESSION)?;
    let denied = json!({"hookSpecificOutput": {"permissionDecision": "deny"}});
    for (answer, expected) in [
        (json!({"decision": "approve"}), approved()),
        (json!({"decision": "deny"}), denied.clone()),
        (json!({"decision": "expired"}), denied.clone()),
        (json!({}), denied),
    ] {
        for (hook_type, source) in [
            ("PreToolUse", "claude"),
            ("pre-tool-use", "codex"),
            ("BeforeTool", "gemini"),
        ] {
            let double = Scripted::answering(answer.clone());
            let call = Call {
                hook_type,
                source,
                ..web_tool(&row, "Write", json!({"file_path": "/x"}))
            };
            let held = hold_with(&hub, ConfigEpoch::unpublished(), Some(double.clone()), call)??;
            assert_eq!(held.as_ref(), Some(&expected), "{hook_type} {answer}");
            assert_eq!(
                double.take(),
                [
                    json!(["count", id]),
                    json!(["tool", id, source, "Write", {"file_path": "/x"}]),
                ],
                "{hook_type} {answer}"
            );
        }
    }
    Ok(())
}

/// `approve_always` approves and unions the tool's key into the session's normalized stored
/// rules; a plain approval stores nothing (hook_hold_open.py:186-194).
#[test]
fn approve_always_is_remembered_and_approve_is_not() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", Some(json!(["Task", " tool:Edit "])))?;
    for (decision, stored) in [
        ("approve", json!(["Task", " tool:Edit "])),
        (
            "approve_always",
            json!(["tool:Edit", "tool:Task", "tool:Write"]),
        ),
    ] {
        let held = hold_with(
            &hub,
            ConfigEpoch::unpublished(),
            Some(Scripted::answering(json!({"decision": decision}))),
            web_tool(&row, "Write", json!({"file_path": "/x"})),
        )??;
        assert_eq!(held, Some(approved()), "{decision}");
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        let saved: Option<Value> = admin
            .query_one(
                "SELECT approved_tools_json FROM sessions WHERE id = $1::text::uuid",
                &[&SESSION],
            )?
            .try_get(0)?;
        assert_eq!(saved, Some(stored), "{decision}");
    }
    Ok(())
}

/// Three pending interactions deny the next tool without creating one
/// (hook_hold_open.py:172-174); two still hold.
#[test]
fn the_fourth_pending_tool_is_denied() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", None)?;
    let too_many = json!({"hookSpecificOutput": {
        "permissionDecision": "deny",
        "permissionDecisionReason": "too_many_pending",
    }});
    for (pending, expected, calls) in [(2, approved(), 2), (3, too_many, 1)] {
        let double = Arc::new(Scripted {
            pending,
            answer: Some(json!({"decision": "approve"})),
            ..Scripted::default()
        });
        let held = hold_with(
            &hub,
            ConfigEpoch::unpublished(),
            Some(double.clone()),
            web_tool(&row, "Write", json!({})),
        )??;
        assert_eq!(held, Some(expected), "{pending} pending");
        assert_eq!(double.take().len(), calls, "{pending} pending");
    }
    Ok(())
}

/// A web-chat question is held, and its answers join the translated answer as
/// `additionalContext` (hook_hold_open.py:197-207, hook_responses.py:217-226).
#[test]
fn a_web_chat_question_returns_its_answers() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", None)?;
    let id = uuid(SESSION)?;
    for (input, asked, answer, answers) in [
        (
            json!({"question": "Proceed?"}),
            "Proceed?",
            json!({"decision": "answer", "response": {"answers": {"Proceed?": "yes"}}}),
            json!({"Proceed?": "yes"}),
        ),
        (json!({}), "", json!({}), json!({})),
    ] {
        let double = Scripted::answering(answer);
        let call = Call {
            hook_type: "AskUserQuestion",
            payload: json!({"input_data": input}),
            ..web_tool(&row, "AskUserQuestion", json!({}))
        };
        let held = hold_with(&hub, ConfigEpoch::unpublished(), Some(double.clone()), call)??;
        let mut expected = translated_allow();
        expected.insert("additionalContext".to_owned(), answers);
        assert_eq!(held, Some(Value::Object(expected)), "{asked:?}");
        assert_eq!(
            double.take(),
            [json!(["question", id, "claude", asked])],
            "{asked:?}"
        );
    }
    Ok(())
}

fn terminal_question<'a>(row: &'a SessionRow, hook_type: &'a str) -> Call<'a> {
    Call {
        hook_type,
        payload: json!({"input_data": {
            "tool_name": "AskUserQuestion",
            "tool_use_id": "t1",
            "tool_input": {"questions": []},
        }}),
        ..web_tool(row, "AskUserQuestion", json!({}))
    }
}

/// A terminal session's question is offered through Interactions. Its answer merges into the
/// translated answer, no answer keeps it, and a failure is an error (hook_hold_open.py:71-90,
/// telegram_questions.py:107-115).
#[test]
fn a_terminal_question_takes_the_attached_answer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "terminal", None)?;
    let asked = json!(["terminal", uuid(SESSION)?, "Permission", "t1", {"questions": []}]);
    let decision = json!({"behavior": "allow", "updatedInput": {"answers": {"Q": "A"}}});
    let answer = json!({"hookSpecificOutput": {
        "hookEventName": "PermissionRequest", "decision": decision,
    }});
    let merged = json!({"continue": true, "hookSpecificOutput": {
        "hookEventName": "PermissionRequest", "additionalContext": "kept", "decision": decision,
    }});
    for hook_type in ["PermissionRequest", "permission-request"] {
        for (scripted, expected) in [
            (Some(answer.clone()), Some(Some(merged.clone()))),
            (Some(Value::Null), Some(None)),
            (None, None),
        ] {
            let double = Arc::new(Scripted {
                terminal: scripted,
                ..Scripted::default()
            });
            let held = hold_with(
                &hub,
                ConfigEpoch::unpublished(),
                Some(double.clone()),
                terminal_question(&row, hook_type),
            )?;
            assert_eq!(held.ok(), expected, "{hook_type}");
            assert_eq!(double.take(), std::slice::from_ref(&asked), "{hook_type}");
        }
    }
    Ok(())
}

/// A completed terminal question settles first, even when the translated answer denies, and
/// neither its result nor its failure changes that answer (hooks.py:608-615).
#[test]
fn a_completed_terminal_question_settles_even_when_denied() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "terminal", None)?;
    let settled = json!(["terminal", uuid(SESSION)?, "AfterTool", "t1", {"questions": []}]);
    for hook_type in ["PostToolUse", "post-tool-use"] {
        for result in [translated_allow(), object(json!({"decision": "block"}))] {
            for terminal in [Some(Value::Null), None] {
                let double = Arc::new(Scripted {
                    terminal,
                    ..Scripted::default()
                });
                let call = Call {
                    result: result.clone(),
                    ..terminal_question(&row, hook_type)
                };
                let held =
                    hold_with(&hub, ConfigEpoch::unpublished(), Some(double.clone()), call)??;
                assert_eq!(held, None, "{hook_type}");
                assert_eq!(double.take(), std::slice::from_ref(&settled), "{hook_type}");
            }
        }
    }
    Ok(())
}

/// Rust-only hardening on a bound, approving double: a remote held kind is refused before
/// Interactions are asked (hold_open.rs apply).
#[test]
fn a_remote_hold_never_reaches_bound_interactions() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", Some(json!(["tool:Edit"])))?;
    let double = Scripted::answering(json!({"decision": "approve"}));
    for hook_type in ["PreToolUse", "AskUserQuestion"] {
        let call = Call {
            scope: EpochScope::Remote(Uuid::from_u128(0x10)),
            hook_type,
            ..web_tool(&row, "Edit", json!({"file_path": "/x"}))
        };
        let held = hold_with(&hub, ConfigEpoch::unpublished(), Some(double.clone()), call)?;
        assert!(held.is_err(), "{hook_type} must be refused, got {held:?}");
        assert_eq!(double.take(), Vec::<Value>::new(), "{hook_type}");
    }
    Ok(())
}

/// Guard: what the hold leaves alone never reaches a bound, approving double: no session,
/// unmapped and web-chat after-tool kinds, a terminal session's tool, a terminal question from
/// another source or a remote epoch, and a terminal PermissionRequest or PostToolUse for another
/// tool (hook_hold_open.py:39-42,71-77).
#[test]
fn deliveries_outside_the_hold_never_reach_bound_interactions() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let terminal = session(&hub, "terminal", None)?;
    let web = SessionRow {
        session_type: "web_chat".to_owned(),
        ..terminal.clone()
    };
    let edit = |row, hook_type| Call {
        hook_type,
        ..web_tool(row, "Edit", json!({"file_path": "/x"}))
    };
    let mut calls = vec![
        Call {
            session: None,
            ..edit(&web, "PreToolUse")
        },
        edit(&terminal, "PreToolUse"),
    ];
    for hook_type in ["SessionStart", "Stop", "PermissionRequest", "PostToolUse"] {
        calls.push(edit(&web, hook_type));
    }
    for hook_type in ["PermissionRequest", "PostToolUse"] {
        calls.push(edit(&terminal, hook_type));
        calls.push(Call {
            source: "codex",
            ..terminal_question(&terminal, hook_type)
        });
        calls.push(Call {
            scope: EpochScope::Remote(Uuid::from_u128(0x10)),
            ..terminal_question(&terminal, hook_type)
        });
    }
    let double = Arc::new(Scripted {
        answer: Some(json!({"decision": "approve"})),
        terminal: Some(json!({"decision": "approve"})),
        ..Scripted::default()
    });
    for (index, call) in calls.into_iter().enumerate() {
        let hook_type = call.hook_type;
        let held = hold_with(&hub, ConfigEpoch::unpublished(), Some(double.clone()), call)??;
        assert_eq!(held, None, "case {index} {hook_type}");
        assert_eq!(
            double.take(),
            Vec::<Value>::new(),
            "case {index} {hook_type}"
        );
    }
    Ok(())
}
