//! Backend adapters for terminal WebSocket effects and node writes.

use std::sync::Arc;

use gobby_terminals::repository::Terminal;
use gobby_terminals::turn_observer::OperatorWriteOutcome;
use gobby_terminals::write::{BoxFuture, Delivery, Kind, Runtime, Stage, Step, WriteFailure};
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

impl TerminalWsEffects {
    /// `terminals.attach_history_lines`, read for each attach because it can change.
    pub(super) async fn history_lines(&self) -> anyhow::Result<usize> {
        let stored: Option<String> = self
            .pool
            .transaction(None, async |tx| {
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

    /// Invokes a worker op. An error is the reason the client is told.
    pub(super) async fn invoke(&self, op: &str, params: Value) -> Result<Value, String> {
        let ops = self.ops.as_ref().ok_or("the worker is unavailable")?;
        ops.invoke(op, params, Instant::now() + INVOKE_DEADLINE)
            .await
            .map_err(|error| match error {
                OpError::OpFailed(message) => message,
                OpError::Deadline => "the worker did not answer in time".to_owned(),
                OpError::NotServing
                | OpError::UnknownCommand
                | OpError::Unwritten
                | OpError::Channel => "the worker is unavailable".to_owned(),
            })
    }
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
        Err(OpError::NotServing | OpError::UnknownCommand | OpError::Unwritten) => unavailable(),
        Err(OpError::Deadline | OpError::Channel | OpError::OpFailed(_)) => unknown(),
    }
}

#[cfg(test)]
#[path = "terminal_effects/tests.rs"]
mod tests;

pub(super) struct NodeRuntime(pub Option<Arc<HubNodes>>);

impl Runtime for NodeRuntime {
    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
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
