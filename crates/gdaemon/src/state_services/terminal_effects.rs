//! Backend adapters for terminal WebSocket effects and node writes.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use gobby_terminals::repository::Terminal;
use gobby_terminals::turn_observer::OperatorWriteOutcome;
use gobby_terminals::write::{
    BoxFuture, Delivery, Kind, PromptIdentity, Runtime, Stage, Step, WriteFailure,
};
use gobby_terminals::ws::OperatorWrite;
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::terminal_ws::{ATTACH_HISTORY_LINES, TerminalWsEffects};
use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};
use crate::node_commands::{
    CONTRACT_VERSION, CommandFrame, CommandTag, ReplyFrame, Stage as NodeStage, WriteCommand,
    WriteCommandName, WriteKind, WritePayload,
};
use crate::nodes::{HubNodes, internal_api};

/// Terminal tool effects. Worker invocations are held to `invoke_budget`.
pub(crate) struct TerminalToolEffects<C> {
    pub ops: WorkerOps<C>,
    pub invoke_budget: Duration,
    #[cfg(unix)]
    pub native_gate: Option<Arc<crate::terminal_tools::target_gate::NativeTargetGate>>,
}

#[derive(serde::Deserialize)]
pub(crate) struct Capture {
    pub text: String,
    pub truncated: bool,
    pub dropped_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

#[cfg(unix)]
impl From<gobby_terminals::control::Snapshot> for Capture {
    fn from(snapshot: gobby_terminals::control::Snapshot) -> Self {
        Self {
            text: snapshot.text,
            truncated: snapshot.truncated,
            dropped_bytes: snapshot.dropped_bytes,
            total_bytes: snapshot.total_bytes,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "_type")]
pub(crate) enum TargetGate {
    ComposerCleared,
    SendKeysRefusal {
        code: String,
        message: String,
        recovery: Option<String>,
    },
}

#[derive(serde::Deserialize)]
pub(crate) struct Termination {
    pub killed: bool,
    pub error: Option<String>,
}

impl<C: WorkerChannel + Send + 'static> TerminalToolEffects<C> {
    /// The same effects for one caller, refused once the lease `pool` holds for it now was lost.
    pub(crate) fn under_lease(&self, pool: &Pool) -> Self {
        Self {
            ops: self.ops.under_lease(pool),
            invoke_budget: self.invoke_budget,
            #[cfg(unix)]
            native_gate: self.native_gate.clone(),
        }
    }

    async fn invoke(&self, op: &str, params: Value) -> Result<Value, OpError> {
        self.ops
            .invoke(op, params, Instant::now() + self.invoke_budget)
            .await
    }

    async fn decode<T: serde::de::DeserializeOwned>(
        &self,
        op: &str,
        params: Value,
    ) -> Result<T, OpError> {
        serde_json::from_value(self.invoke(op, params).await?)
            .map_err(|_| OpError::OpFailed("the worker's answer is unreadable".to_owned()))
    }

    pub(crate) async fn capture_terminal(
        &self,
        terminal_id: Uuid,
        lines: i64,
    ) -> Result<Option<Capture>, OpError> {
        #[cfg(unix)]
        if let Some(gate) = &self.native_gate {
            return gate
                .capture_from_host(terminal_id, None, lines)
                .await
                .map(|snapshot| snapshot.map(Capture::from));
        }
        self.decode(
            "capture_terminal",
            json!({"terminal_id": terminal_id, "lines": lines}),
        )
        .await
    }

    pub(crate) async fn capture_bound_terminal(
        &self,
        terminal: &Terminal,
        lines: i64,
    ) -> Result<Option<Capture>, OpError> {
        #[cfg(unix)]
        if let Some(gate) = &self.native_gate {
            return gate
                .capture_from_host(terminal.id, Some(terminal), lines)
                .await
                .map(|snapshot| snapshot.map(Capture::from));
        }
        self.capture_terminal(terminal.id, lines).await
    }

    pub(crate) async fn send_keys_target_refusal(
        &self,
        session_id: &str,
        terminal_context: Option<&Value>,
        clear_held: bool,
        composer_gate: bool,
    ) -> Result<Option<TargetGate>, OpError> {
        self.decode(
            "send_keys_target_refusal",
            json!({
                "session_id": session_id,
                "terminal_context": terminal_context,
                "clear_held": clear_held,
                "composer_gate": composer_gate,
            }),
        )
        .await
    }

    pub(crate) async fn write_terminal(&self, request: Value) -> Result<Value, OpError> {
        // A transport failure can follow a completed write. Invoke exactly once.
        self.invoke("write_terminal", json!({"request": request}))
            .await
    }

    pub(crate) async fn terminate_terminal(
        &self,
        terminal: &Terminal,
    ) -> Result<Termination, OpError> {
        #[cfg(unix)]
        if let Some(gate) = &self.native_gate {
            if self.ops.lease_lost() {
                return Err(OpError::NotServing);
            }
            return gate
                .terminate_on_host(terminal)
                .await
                .map(|killed| Termination {
                    killed,
                    error: None,
                });
        }
        self.decode("terminate_terminal", json!({"terminal_id": terminal.id}))
            .await
    }
}

impl<C: WorkerChannel + Send + 'static> TerminalWsEffects<C> {
    /// `terminals.attach_history_lines`, read for each attach because it can change.
    pub(super) async fn history_lines(&self) -> anyhow::Result<usize> {
        let stored: Option<String> = self
            .pool
            .read_snapshot(async |tx| {
                let row = tx
                    .query_opt(
                        "SELECT value FROM config_store WHERE key = 'terminals.attach_history_lines'",
                        &[],
                    )
                    .await?;
                anyhow::Ok(row.map(|row| row.try_get(0)).transpose()?)
            })
            .await?;
        stored.map_or(Ok(ATTACH_HISTORY_LINES), |value| {
            Ok(serde_json::from_str(&value)?)
        })
    }

    /// The worker handle for one effect, refused once this caller's lease was lost.
    pub(super) fn leased_ops(&self) -> Option<WorkerOps<C>> {
        self.ops.as_ref().map(|ops| ops.under_lease(&self.pool))
    }

    /// Invokes a worker op that only reads. An error is the reason the client is told.
    pub(super) async fn invoke(&self, op: &str, params: Value) -> Result<Value, String> {
        invoke(self.ops.as_deref(), op, params).await
    }

    /// Invokes a worker op that changes a terminal, under this caller's lease.
    pub(super) async fn effect(&self, op: &str, params: Value) -> Result<Value, String> {
        invoke(self.leased_ops().as_ref(), op, params).await
    }
}

async fn invoke<C: WorkerChannel + Send + 'static>(
    ops: Option<&WorkerOps<C>>,
    op: &str,
    params: Value,
) -> Result<Value, String> {
    let ops = ops.ok_or("the worker is unavailable")?;
    ops.invoke(op, params, Instant::now() + INVOKE_DEADLINE)
        .await
        .map_err(|error| match error {
            OpError::OpFailed(message) => message,
            OpError::Deadline => "the worker did not answer in time".to_owned(),
            OpError::NotServing
            | OpError::UnknownCommand
            | OpError::Unwritten
            | OpError::Channel
            | OpError::Inadmissible => "the worker is unavailable".to_owned(),
        })
}

pub(super) async fn operator<C: WorkerChannel + Send + 'static>(
    ops: Option<&WorkerOps<C>>,
    terminal: &Terminal,
    request: &OperatorWrite,
) -> OperatorWriteOutcome {
    let unavailable = || OperatorWriteOutcome::Refused {
        reason: "runtime_unavailable".into(),
    };
    let unknown = || OperatorWriteOutcome::Indeterminate {
        reason: "indeterminate_backend".into(),
    };
    let Some(ops) = ops else {
        return unavailable();
    };
    let kind = match request.kind {
        Kind::Input => "input",
        Kind::Paste => "paste",
        Kind::Text | Kind::Key => return unavailable(),
    };
    let params = json!({
        "terminal_id": terminal.id,
        "attachment_id": request.lease.attachment_id.simple().to_string(),
        "action_key": request.action_key,
        "kind": kind,
        "payload": request.payload,
        "terminal": terminal,
    });
    let result = ops
        .invoke(
            "terminal_operator_write",
            params,
            Instant::now() + INVOKE_DEADLINE,
        )
        .await;
    match result {
        Ok(reply) => match (reply["outcome"].as_str(), reply.get("reason")) {
            (Some("delivered"), Some(Value::Null)) => OperatorWriteOutcome::Delivered,
            (Some("refused"), Some(Value::String(reason))) => OperatorWriteOutcome::Refused {
                reason: reason.to_owned(),
            },
            (Some("indeterminate"), Some(Value::String(reason))) => {
                OperatorWriteOutcome::Indeterminate {
                    reason: reason.to_owned(),
                }
            }
            _ => unknown(),
        },
        // Each of these wrote nothing, so the write is refused, not indeterminate.
        Err(
            OpError::NotServing
            | OpError::UnknownCommand
            | OpError::Unwritten
            | OpError::Inadmissible,
        ) => unavailable(),
        Err(OpError::Deadline | OpError::Channel | OpError::OpFailed(_)) => unknown(),
    }
}

#[cfg(test)]
#[path = "terminal_effects/tests.rs"]
mod tests;

pub(crate) struct NodeRuntime(pub Option<Arc<HubNodes>>);

impl Runtime for NodeRuntime {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        self.send(terminal, step, None)
    }

    /// The node compares the prompt with its pane under the run's turn, before it types.
    fn write_answer<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
        prompt: &'a PromptIdentity,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        self.send(terminal, step, Some(prompt))
    }
}

impl NodeRuntime {
    fn send<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
        prompt: Option<&'a PromptIdentity>,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            let kind = match step.kind {
                Kind::Text => WriteKind::Text,
                Kind::Key => WriteKind::Key,
                Kind::Input => WriteKind::Input,
                Kind::Paste => WriteKind::Paste,
            };
            let id = Uuid::new_v4();
            let frame = CommandFrame::Write(WriteCommand {
                frame_type: CommandTag,
                v: CONTRACT_VERSION,
                request_id: id.to_string(),
                command: WriteCommandName,
                payload: WritePayload {
                    terminal_id: terminal.id.to_string(),
                    kind,
                    data: step.payload.clone(),
                    submit: step.submit,
                    attention_id: prompt.map(|prompt| prompt.attention_id.clone()),
                    fingerprint: prompt.map(|prompt| prompt.fingerprint.clone()),
                },
            });
            let reply = internal_api::dispatch(
                self.0.as_deref(),
                terminal.machine_id,
                id,
                frame,
                internal_api::DEFAULT_COMMAND_TIMEOUT_MS,
            )
            .await;
            match reply {
                ReplyFrame::Ok(_) => Ok(Delivery::Delivered),
                ReplyFrame::Err(reply) => match reply.error.stage {
                    None => Ok(Delivery::Uncertain {
                        detail: reply.error.code,
                    }),
                    Some(stage) => Err(WriteFailure {
                        stage: match stage {
                            NodeStage::None => Stage::None,
                            NodeStage::Partial => Stage::Partial,
                        },
                        code: reply.error.code,
                        detail: reply.error.message,
                    }),
                },
            }
        })
    }
}
