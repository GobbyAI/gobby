use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gobby_agents::messaging::admission::{RECIPIENT_REFUSED, REFUSAL, Sender, recipient_policy};
use gobby_core::mcp::{
    LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolServer,
};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::transcript_service::{HubTranscripts, HubTranscriptsSource};
use gobby_terminals::repository::{self, Backend, State, Terminal};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::agent_tools::MailboxFacts;
use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};
use crate::state_services::terminal_effects::{TargetGate, TerminalToolEffects};
use gobby_core::session_ref;

mod caller_scope;
pub(crate) mod target_gate;
mod transcript;

/// The hub's transcripts as the terminal tools read them. The family is built before the
/// daemon's transcript host and configuration exist, so serve binds the source once they do,
/// whatever route the Sessions family takes.
#[derive(Clone, Default)]
pub(crate) struct TerminalTranscripts(Arc<OnceLock<HubTranscriptsSource>>);

impl TerminalTranscripts {
    /// Binds `source`. Only the first bind takes; a later one is ignored.
    pub(crate) fn bind(&self, source: HubTranscriptsSource) {
        let _ignored = self.0.set(source);
    }

    /// The bound source's transcripts. Unbound, there are none, and a capture refuses them as
    /// it refuses an absent source.
    fn current(&self) -> Option<HubTranscripts> {
        self.0.get().and_then(|source| source())
    }
}

pub(crate) fn family<C: WorkerChannel + Send + 'static>(
    pool: Arc<Pool>,
    ops: WorkerOps<C>,
    transcripts: TerminalTranscripts,
    native_gate: Option<Arc<target_gate::NativeTargetGate>>,
) -> Box<dyn ToolFamily> {
    family_with_owner(
        pool,
        ops,
        Arc::new(move || transcripts.current()),
        INVOKE_DEADLINE,
        native_gate,
    )
}

/// The family over a given source of the hub's transcripts, each worker invoke held to
/// `invoke_budget`.
#[cfg(test)]
fn family_with<C: WorkerChannel + Send + 'static>(
    pool: Arc<Pool>,
    ops: WorkerOps<C>,
    transcripts: HubTranscriptsSource,
    invoke_budget: Duration,
) -> Box<dyn ToolFamily> {
    family_with_owner(pool, ops, transcripts, invoke_budget, None)
}

fn family_with_owner<C: WorkerChannel + Send + 'static>(
    pool: Arc<Pool>,
    ops: WorkerOps<C>,
    transcripts: HubTranscriptsSource,
    invoke_budget: Duration,
    native_gate: Option<Arc<target_gate::NativeTargetGate>>,
) -> Box<dyn ToolFamily> {
    Box::new(TerminalTools(Arc::new(TerminalService {
        pool,
        effects: TerminalToolEffects {
            ops,
            invoke_budget,
            native_gate,
        },
        transcripts,
    })))
}

struct TerminalTools<C>(Arc<TerminalService<C>>);

struct TerminalService<C> {
    pool: Arc<Pool>,
    effects: TerminalToolEffects<C>,
    transcripts: HubTranscriptsSource,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureArgs {
    session_id: String,
    #[serde(default = "capture_lines")]
    lines: i64,
}

fn capture_lines() -> i64 {
    50
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct SendKeysArgs {
    session_id: String,
    keys: String,
    #[serde(default = "literal_default")]
    literal: bool,
    #[serde(default)]
    idempotency_key: Option<String>,
}

fn literal_default() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendWakeArgs {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminateArgs {
    reference: String,
}

// Preserve the schemas served by the Python tool registry. Serde checks unknown
// fields when the call is dispatched, matching the Python argument validator.
impl JsonSchema for CaptureArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "CaptureArgs".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "session_id": {"type": "string"},
                "lines": {"type": "integer", "default": capture_lines()},
            },
            "required": ["session_id"],
        })
    }
}

impl JsonSchema for SendKeysArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SendKeysArgs".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "session_id": {"type": "string"},
                "keys": {"type": "string"},
                "literal": {"type": "boolean", "default": literal_default()},
                "idempotency_key": {"type": "string"},
            },
            "required": ["session_id", "keys"],
        })
    }
}

impl JsonSchema for SendWakeArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SendWakeArgs".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {"session_id": {"type": "string"}},
            "required": ["session_id"],
        })
    }
}

impl JsonSchema for TerminateArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "TerminateArgs".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {"reference": {"type": "string"}},
            "required": ["reference"],
        })
    }
}

impl<C: WorkerChannel + Send + 'static> ToolFamily for TerminalTools<C> {
    fn server(&self) -> ToolServer {
        let capture = Arc::clone(&self.0);
        let keys = Arc::clone(&self.0);
        let wake = Arc::clone(&self.0);
        let terminate = Arc::clone(&self.0);
        ToolServer::new(
            gobby_sessions::mcp::SERVER,
            gobby_sessions::mcp::SERVER_DESCRIPTION,
            vec![
                ToolDefinition::new(
                    "capture_output",
                    "Take a one-shot diagnostic snapshot of the last N lines of a session's \
                     terminal output. Useful for inspecting permission dialogs, trust prompts, \
                     or other state not visible through hooks. For terminal-pattern waits, use \
                     gobby-agents:wait_for_output instead of repeated capture_output calls.",
                    move |ctx, args| {
                        let service = Arc::clone(&capture);
                        async move { Ok(service.capture_output(&ctx, args).await) }
                    },
                )
                .read_only(true)
                .terminal_control(true),
                ToolDefinition::new(
                    "send_keys",
                    "Send keystrokes to a session's terminal. This is for terminal control; use \
                     `gobby-agents:send_message` for direct cross-session agent communication. \
                     Autonomous agent-run sessions cannot use this tool. Targets must be the caller, \
                     in the same project, or in the same agent tree. Use literal=true (default) to \
                     paste text — one or more trailing \\n characters produce exactly one Enter after \
                     the literal paste settles. Use literal=false for native key names \
                     (for example ctrl_u); unsupported names \
                     fail on managed panes instead of becoming text. An optional \
                     idempotency_key is 1 to 128 characters from \
                     [A-Za-z0-9._:-]; retries preserve indeterminate outcomes without redispatch.",
                    move |ctx, args| {
                        let service = Arc::clone(&keys);
                        async move { Ok(service.send_keys(&ctx, args, false).await) }
                    },
                )
                .terminal_control(true),
                ToolDefinition::new(
                    "send_wake",
                    "Wake a session whose agent is stuck at its prompt by typing one fixed line into \
                     its terminal: `continue: check your queued Gobby messages and proceed`, then Enter. \
                     Takes only session_id; no text can be \
                     supplied. The target must admit the caller under its message_sender_capabilities, \
                     the same admission gobby-agents:send_message applies, and its terminal must show an \
                     idle agent composer. Use gobby-agents:send_message for any other message.",
                    move |ctx, args: SendWakeArgs| {
                        let service = Arc::clone(&wake);
                        async move {
                            let request = SendKeysArgs {
                                session_id: args.session_id,
                                keys: "continue: check your queued Gobby messages and proceed\n"
                                    .into(),
                                literal: true,
                                idempotency_key: None,
                            };
                            Ok(service.send_keys(&ctx, request, true).await)
                        }
                    },
                ),
                ToolDefinition::new(
                    "terminate_terminal",
                    "Explicitly terminate a daemon-tracked terminal by terminal id or root-session \
                     reference. Closing a pane, tab, or workspace also kills its terminals, \
                     including adopted terminals. Quitting gclient leaves terminals running.",
                    move |ctx, args| {
                        let service = Arc::clone(&terminate);
                        async move { Ok(service.terminate_terminal(&ctx, args).await) }
                    },
                ),
            ],
        )
    }
}

/// A session actor for terminal effects.
struct Actor {
    id: Uuid,
    project_id: Option<Uuid>,
}

struct Session {
    id: String,
    project_id: Option<Uuid>,
    session_type: String,
    terminal_context: Option<Value>,
    machine_id: Uuid,
    source: String,
    transcript_path: Option<String>,
}

impl<C: WorkerChannel + Send + 'static> TerminalService<C> {
    async fn session(
        &self,
        reference: &str,
        project: Option<&str>,
    ) -> anyhow::Result<Option<Session>> {
        let client = self.pool.get().await?;
        let Some(id) = session_ref::resolve(&client, reference, project).await? else {
            return Ok(None);
        };
        client
            .query_opt(
                "SELECT project_id, session_type, terminal_context::text, transcript_path,
                        machine_id, source
                 FROM sessions WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?
            .map(|row| {
                let terminal_context: Option<String> = row.try_get(2)?;
                Ok(Session {
                    id,
                    project_id: row.try_get(0)?,
                    session_type: row.try_get(1)?,
                    terminal_context: terminal_context
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()?,
                    transcript_path: row.try_get(3)?,
                    machine_id: row.try_get(4)?,
                    source: row.try_get(5)?,
                })
            })
            .transpose()
    }

    async fn terminal_for_session(
        &self,
        session: &Session,
        use_context: bool,
    ) -> anyhow::Result<Option<Terminal>> {
        terminal_for_session(
            &self.pool,
            &session.id,
            session.project_id,
            &session.session_type,
            session.terminal_context.as_ref(),
            use_context,
        )
        .await
    }
}

/// Resolve a terminal for a session that the caller has already admitted.
pub(crate) async fn terminal_for_session(
    pool: &Pool,
    session_id: &str,
    project_id: Option<Uuid>,
    session_type: &str,
    terminal_context: Option<&Value>,
    use_context: bool,
) -> anyhow::Result<Option<Terminal>> {
    let session_id = Uuid::parse_str(session_id)?;
    pool.transaction(None, async |tx| {
        if let Some(id) = repository::session_binding::live_for_session(tx, session_id).await? {
            return Ok(repository::get(tx, id).await?.filter(|terminal| {
                terminal.session_id == Some(session_id)
                    && matches!(terminal.state, State::Live | State::Pending)
            }));
        }
        if !use_context || session_type != "terminal" {
            return Ok(None);
        }
        let Some(id) = terminal_context
            .and_then(|context| context.get("gobby_terminal_id"))
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            return Ok(None);
        };
        Ok(repository::get(tx, id).await?.filter(|terminal| {
            matches!(terminal.state, State::Live | State::Pending)
                && Some(terminal.project_id) == project_id
                && terminal.agent_run_id.is_none()
                && terminal.session_id.is_none_or(|bound| bound == session_id)
        }))
    })
    .await
}

impl<C: WorkerChannel + Send + 'static> TerminalService<C> {
    async fn capture_output(&self, ctx: &ToolContext, args: CaptureArgs) -> Value {
        let reader = match self.capture_reader(ctx).await {
            Ok(reader) => reader,
            Err(refusal) => return refusal,
        };
        let session = match Uuid::parse_str(&args.session_id) {
            Ok(id) => {
                let canonical = id.to_string();
                self.session(&canonical, None)
                    .await
                    .ok()
                    .flatten()
                    .filter(|session| session.id == canonical)
            }
            Err(_) => None,
        };
        if let (Some(reader), Some(target)) = (&reader, &session)
            && let Err(refusal) = self.capture_admits(reader, target).await
        {
            return refusal;
        }
        // Only the pane bound to the session is read; a pane its stored context names is not.
        if let Some(session) = &session
            && let Ok(Some(terminal)) = self.terminal_for_session(session, false).await
            && let Ok(Some(snapshot)) = self
                .effects
                .capture_bound_terminal(&terminal, args.lines)
                .await
        {
            let via = match terminal.backend {
                Backend::Native => "native",
            };
            return json!({
                "success": true, "output": snapshot.text, "via": via,
                "truncated": snapshot.truncated, "dropped_bytes": snapshot.dropped_bytes,
                "total_bytes": snapshot.total_bytes,
            });
        }
        let transcript_error = match transcript::capture(
            session.as_ref().map(|row| transcript::Stored {
                machine: row.machine_id,
                source: &row.source,
                path: row.transcript_path.as_deref(),
            }),
            args.lines,
            (self.transcripts)(),
        )
        .await
        {
            Ok(capture) => return capture,
            Err(error) => error,
        };
        json!({
            "success": false, "error_code": "no_live_pane_or_transcript",
            "error": format!("No live managed terminal for session {}", args.session_id),
            "transcript_error": transcript_error,
        })
    }

    async fn send_keys(&self, ctx: &ToolContext, mut args: SendKeysArgs, wake: bool) -> Value {
        if args
            .idempotency_key
            .as_ref()
            .is_some_and(|key| !valid_idempotency_key(key))
        {
            return refused(
                "invalid_idempotency_key",
                "idempotency_key must be 1 to 128 characters from [A-Za-z0-9._:-]",
            );
        }
        let key = args
            .idempotency_key
            .take()
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
        let mut answer = self.deliver(ctx, &args, wake, &key).await;
        answer["idempotency_key"] = json!(key);
        answer
    }

    async fn deliver(
        &self,
        ctx: &ToolContext,
        args: &SendKeysArgs,
        wake: bool,
        key: &str,
    ) -> Value {
        let reference = &args.session_id;
        let keys = args.keys.as_str();
        let api_key_owner = self.effects.native_gate.is_some()
            && matches!(&ctx.caller, Some(ToolCaller::ApiKey { .. }));
        if api_key_owner
            && crate::mcp::in_process::ApiKeyDispatchCaller::from_context(ctx).is_none()
        {
            return unconfirmed();
        }
        // Only a verified caller with a dispatch session reaches terminal effects.
        let (Some(caller), Some(sender)) = (&ctx.caller, ctx.session_id.as_deref()) else {
            return refused(
                "send_keys_caller_required",
                "send_keys requires current MCP SessionContext",
            );
        };
        if wake
            && let ToolCaller::Session { session_id, .. } | ToolCaller::Agent { session_id, .. } =
                caller
            && !Uuid::parse_str(sender).is_ok_and(|id| Uuid::parse_str(session_id).ok() == Some(id))
        {
            return refused(
                "send_keys_caller_mismatch",
                "The verified caller session must match the send_wake dispatch session.",
            );
        }
        let target = match self.session(reference, ctx.project_id.as_deref()).await {
            Ok(Some(target)) => target,
            Ok(None) if api_key_owner => return unconfirmed(),
            Ok(None) => {
                return refused(
                    "send_keys_target_not_found",
                    format!("Session '{reference}' not found"),
                );
            }
            Err(_) => return unconfirmed(),
        };
        let forbidden_speed_command = !wake && speed_command(keys);
        if !api_key_owner
            && let Some(response) = self
                .send_policy_refusal(caller, sender, &target.id, wake, forbidden_speed_command)
                .await
        {
            return response;
        }
        // The gate and the write act only on the pane bound to the target. Python's gate falls
        // back to the pane the stored context names (storage/terminals.py:430); native never
        // gates, clears or types into that pane.
        let bound = match self.terminal_for_session(&target, false).await {
            Ok(Some(terminal)) => terminal,
            Ok(None) if api_key_owner => return unconfirmed(),
            Ok(None) => {
                return json!({"success": false, "error_code": "send_keys_no_live_terminal",
                    "error": NO_LIVE_TERMINAL, "recovery": null});
            }
            Err(_) => return unconfirmed(),
        };

        if let Some(gate) = &self.effects.native_gate {
            if Uuid::parse_str(&target.id).ok() != bound.session_id
                || Some(bound.project_id) != target.project_id
                || bound.machine_id != target.machine_id
            {
                return unconfirmed();
            }
            if api_key_owner && (wake || forbidden_speed_command) {
                if !gate
                    .api_key_admits(ctx, &bound, self.effects.invoke_budget)
                    .await
                {
                    return unconfirmed();
                }
                if let Some(response) = self
                    .send_policy_refusal(caller, sender, &target.id, wake, forbidden_speed_command)
                    .await
                {
                    return response;
                }
            }
            return gate
                .deliver_keys(ctx, bound, args, wake, key, self.effects.invoke_budget)
                .await;
        }

        let named = (!args.literal).then(|| crate::casefold::casefold(keys));
        let clear_held = named
            .as_deref()
            .is_some_and(|key| matches!(key, "ctrl_u" | "ctrl_k" | "backspace" | "delete"));
        let context = target
            .terminal_context
            .as_ref()
            .filter(|context| context.is_object());
        let cleared = match self
            .effects
            .under_lease(&self.pool)
            .send_keys_target_refusal(&target.id, context, clear_held, wake)
            .await
        {
            Ok(None) => false,
            Ok(Some(TargetGate::ComposerCleared)) => true,
            Ok(Some(TargetGate::SendKeysRefusal {
                code,
                message,
                recovery,
            })) => {
                // The gate's typed refusal answers without a write.
                return json!({"success": false, "error_code": code, "error": message, "recovery": recovery});
            }
            Err(_) => return unconfirmed(),
        };
        // Both a clear acknowledgement and a pending write require the same live binding.
        let terminal = match self.terminal_for_session(&target, false).await {
            Ok(Some(terminal)) if target_gate::same_binding(&bound, &terminal) => terminal,
            _ => return unconfirmed(),
        };
        if cleared {
            return json!({"success": true, "cleared": true});
        }
        let (kind, payload, submit) = match named.as_deref() {
            Some(key) if named_key(key) => ("key", key, false),
            Some(_) => {
                return refused(
                    "send_keys_named_key_unsupported",
                    format!("Unsupported named key for managed terminal: {keys}"),
                );
            }
            None => ("text", keys.trim_end_matches('\n'), keys.ends_with('\n')),
        };
        // Python checks ownership inside the write coordinator, after the named-key refusal.
        if !self.write_owner_admits(caller, &terminal).await {
            return json!({
                "success": false, "error_code": "terminal_write_failed",
                "error": "terminal write failed at stage none", "stage": "none",
                "indeterminate": false,
            });
        }
        let request = json!({
            "terminal_id": terminal.id,
            "action_key": format!("mcp-send-keys:{}:{key}", target.id),
            "origin": "daemon", "kind": kind, "payload": payload,
            "submit": submit, "idempotency_key": key,
        });
        let effects = self.effects.under_lease(&self.pool);
        write_result(effects.write_terminal(request).await, &target.id)
    }

    async fn send_policy_refusal(
        &self,
        caller: &ToolCaller,
        sender: &str,
        target: &str,
        wake: bool,
        forbidden_speed_command: bool,
    ) -> Option<Value> {
        if forbidden_speed_command {
            return Some(refused(
                "send_keys_speed_command_forbidden",
                "send_keys cannot toggle provider speed mode; ask the user to run it",
            ));
        }
        if wake {
            let (Ok(sender_id), Ok(recipient)) = (Uuid::parse_str(sender), Uuid::parse_str(target))
            else {
                return Some(unconfirmed());
            };
            let sender = if matches!(caller, ToolCaller::DaemonOwned { .. }) {
                Sender::Daemon
            } else {
                Sender::Session(sender_id)
            };
            let facts = MailboxFacts(Arc::clone(&self.pool));
            match recipient_policy(&facts, sender, &[recipient]).await {
                Ok(withheld) if withheld.contains(&recipient) => {
                    return Some(refused(RECIPIENT_REFUSED, REFUSAL));
                }
                Ok(_) => {}
                Err(_) => return Some(unconfirmed()),
            }
        }
        None
    }

    /// Whether the caller may write to the terminal's machine. Python answers every
    /// refusal, a failed read included, as the same stage-none write failure.
    async fn write_owner_admits(&self, caller: &ToolCaller, terminal: &Terminal) -> bool {
        let user = match caller {
            ToolCaller::ApiKey { user_id } | ToolCaller::Browser { user_id } => {
                Some(user_id.as_str())
            }
            ToolCaller::Session { user_id, .. } | ToolCaller::Agent { user_id, .. } => {
                user_id.as_deref()
            }
            // An unbound daemon-owned call reads no machines row (compat.py:488).
            ToolCaller::DaemonOwned {
                launcher: LauncherScope::Unbound { .. },
            } => return true,
            ToolCaller::DaemonOwned {
                launcher: LauncherScope::Bound { user_id, .. },
            } => user_id.as_deref(),
        };
        let Some(user) = user else {
            return false;
        };
        let owner = self
            .pool
            .transaction(None, async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT owner_user_id::text FROM machines WHERE id = $1",
                        &[&terminal.machine_id],
                    )
                    .await?;
                anyhow::Ok(
                    row.map(|row| row.try_get::<_, Option<String>>(0))
                        .transpose()?
                        .flatten(),
                )
            })
            .await;
        matches!(owner, Ok(Some(owner)) if owner == user)
    }

    async fn terminate_terminal(&self, ctx: &ToolContext, args: TerminateArgs) -> Value {
        let Some(caller) = &ctx.caller else {
            return refused(
                "forbidden",
                "Terminal termination requires authenticated request context",
            );
        };
        // actor_scope.py: no session context is the operator; a session actor is its caller row.
        let actor = match ctx.session_id.as_deref() {
            None if matches!(
                caller,
                ToolCaller::ApiKey { .. }
                    | ToolCaller::Browser { .. }
                    | ToolCaller::DaemonOwned { .. }
            ) =>
            {
                None
            }
            None => {
                return refused(
                    "forbidden",
                    "Terminal termination requires an agent credential's session",
                );
            }
            Some(reference) => match self.actor(reference).await {
                Ok(actor) => Some(actor),
                Err(refusal) => return refusal,
            },
        };
        let project = actor
            .as_ref()
            .and_then(|actor| actor.project_id)
            .map(|id| id.to_string());
        let terminal = self
            .resolve_terminal(&args.reference, project.as_deref())
            .await;
        let Ok(Some(terminal)) = terminal else {
            return refused(
                "not_found",
                format!("Terminal or session '{}' not found", args.reference),
            );
        };
        let id = terminal.id;
        if let Some(actor) = &actor
            && !self.admits(actor, &terminal).await
        {
            return refused(
                "forbidden",
                format!("Terminal {id} is outside the actor's project and agent tree"),
            );
        }
        if !matches!(terminal.state, State::Live | State::Orphaned) {
            return refused("not_live", format!("Terminal {id} is not live"));
        }
        let effects = self.effects.under_lease(&self.pool);
        match effects.terminate_terminal(&terminal).await {
            Ok(answer) if answer.error.is_none() && answer.killed => {
                json!({"success": true, "terminal_id": id, "state": "exited"})
            }
            Ok(answer) if answer.error.is_none() => {
                refused("not_live", format!("Terminal {id} is not live"))
            }
            Ok(answer) => refused(
                "terminal_failed",
                format!(
                    "Failed to terminate terminal {id}: {}",
                    answer.error.unwrap_or_default()
                ),
            ),
            Err(error) => refused(
                "terminal_failed",
                format!("Failed to terminate terminal {id}: {}", worker_error(error)),
            ),
        }
    }

    /// Load the calling session; a missing or autonomous caller cannot act on terminals.
    async fn actor(&self, reference: &str) -> Result<Actor, Value> {
        let Ok(id) = Uuid::parse_str(reference) else {
            return Err(refused(
                "forbidden",
                format!("Caller session {reference} not found"),
            ));
        };
        let row = async {
            let client = self.pool.get().await?;
            let row = client
                .query_opt(
                    "SELECT project_id, agent_run_id IS NOT NULL FROM sessions WHERE id = $1",
                    &[&id],
                )
                .await?;
            anyhow::Ok(match row {
                Some(row) => Some((id, row.try_get(0)?, row.try_get::<_, bool>(1)?)),
                None => None,
            })
        }
        .await;
        match row {
            Ok(Some((_, _, true))) => Err(refused(
                "forbidden",
                "Autonomous agent sessions cannot act on terminals",
            )),
            Ok(Some((id, project_id, false))) => Ok(Actor { id, project_id }),
            Ok(None) => Err(refused(
                "forbidden",
                format!("Caller session {reference} not found"),
            )),
            // A failed read confirms nothing about the caller: refuse it as the service
            // being unavailable, never as an absent session.
            Err(_) => Err(refused(
                "terminal_service_unavailable",
                "Daemon-tracked terminal service is unavailable",
            )),
        }
    }

    /// actor_scope.py `admits`: the caller's project, the caller itself, or its agent tree.
    async fn admits(&self, actor: &Actor, terminal: &Terminal) -> bool {
        if actor.project_id == Some(terminal.project_id) {
            return true;
        }
        let Some(bound) = terminal.session_id else {
            return false;
        };
        if bound == actor.id {
            return true;
        }
        self.related(actor.id, bound).await.unwrap_or(false)
    }

    async fn resolve_terminal(
        &self,
        reference: &str,
        project: Option<&str>,
    ) -> anyhow::Result<Option<Terminal>> {
        if let Ok(id) = Uuid::parse_str(reference) {
            let row = self
                .pool
                .transaction(None, async |tx| anyhow::Ok(repository::get(tx, id).await?))
                .await?;
            if row.is_some() {
                return Ok(row);
            }
        }
        let Some(session) = self.session(reference, project).await? else {
            return Ok(None);
        };
        self.terminal_for_session(&session, false).await
    }
}

fn valid_idempotency_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn speed_command(keys: &str) -> bool {
    keys.split_whitespace()
        .next()
        .is_some_and(|word| crate::casefold::casefold(word) == "/fast")
}

fn named_key(key: &str) -> bool {
    matches!(
        key,
        "enter"
            | "escape"
            | "tab"
            | "backspace"
            | "delete"
            | "insert"
            | "ctrl_c"
            | "ctrl_k"
            | "ctrl_l"
            | "ctrl_u"
            | "up"
            | "down"
            | "left"
            | "right"
            | "kp0"
            | "kp1"
            | "kp2"
            | "kp3"
            | "kp4"
            | "kp5"
            | "kp6"
            | "kp7"
            | "kp8"
            | "kp9"
            | "kpdecimal"
            | "kpplus"
            | "kpminus"
            | "kpmul"
            | "kpdiv"
            | "kpenter"
    )
}

/// The gate's refusal for a target with no live terminal (_terminal_send_keys_gate.py:38,
/// :82-83, :352).
const NO_LIVE_TERMINAL: &str = "send_keys refused: the target has no live terminal. \
    Use gobby-agents:send_message for cross-session communication.";

fn refused(code: &'static str, error: impl Into<String>) -> Value {
    json!({"success": false, "error_code": code, "error": error.into()})
}

fn unconfirmed() -> Value {
    refused(
        "send_keys_target_unconfirmed",
        "The target's terminal could not be confirmed",
    )
}

fn worker_error(error: OpError) -> String {
    match error {
        OpError::OpFailed(message) => message,
        OpError::Deadline => "the worker did not answer in time".into(),
        _ => "the worker is unavailable".into(),
    }
}

fn write_result(answer: Result<Value, OpError>, target: &str) -> Value {
    match answer {
        Ok(value) => match value.get("_type").and_then(Value::as_str) {
            Some("Delivered") => json!({"success": true}),
            Some("IndeterminateWrite") => {
                indeterminate(value.get("detail").and_then(Value::as_str))
            }
            Some("Suppressed" | "AutomaticWriteQuarantined") => {
                json!({"success": false, "error": "send_keys failed"})
            }
            _ => {
                // The write shim's refusals (worker/terminal_ops.py:107-117), answered as
                // _terminal_send_keys.py:223-238 and :255-260 do.
                if let (Some(code), Some(error)) = (value.get("code"), value.get("error")) {
                    let error = if code == "terminal_target_unavailable" {
                        json!(format!("No live managed terminal for session {target}"))
                    } else {
                        error.clone()
                    };
                    let mut failure = json!({"success": false, "error_code": code, "error": error});
                    if let Some(stage) = value.get("stage") {
                        failure["stage"] = stage.clone();
                        failure["indeterminate"] = json!(stage == "partial");
                    }
                    return failure;
                }
                indeterminate(None)
            }
        },
        Err(OpError::Channel | OpError::Deadline) => indeterminate(None),
        Err(error) => refused("terminal_write_failed", worker_error(error)),
    }
}

fn indeterminate(detail: Option<&str>) -> Value {
    json!({"success": false, "indeterminate": true,
        "error": detail.filter(|detail| !detail.is_empty()).unwrap_or("send_keys write was indeterminate")})
}

#[cfg(test)]
#[path = "terminal_tools/tests.rs"]
pub(crate) mod tests;
