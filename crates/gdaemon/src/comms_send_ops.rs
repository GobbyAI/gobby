//! Adapter sends over Python's `communications.send` worker op (`worker/ops.py`,
//! `worker/services.py`), until COMMS-2's adapters own the connections (CP-WAVE5-CUT).
//!
//! Dormant: nothing in production builds this yet, and the communications family keeps its
//! send rows on Python until CP-WAVE3-CUT. Only the native send rows may hold it, after
//! running the checks Python's tools run, because the op binds no caller.
//!
//! A raised owner's text can carry a platform URL, which for a webhook channel is a secret:
//! it is returned to the caller as Python's tools return it, and never logged here.

use gobby_comms::send::{CommsSend, SendCall, SendError, SendOutcome, SendRequest};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};

const SEND_OP: &str = "communications.send";

/// The send owner, reached through the attached worker generation.
pub struct WorkerCommsSend<C = WorkerLink> {
    ops: WorkerOps<C>,
}

impl<C> WorkerCommsSend<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self { ops }
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> CommsSend for WorkerCommsSend<C> {
    fn send<'a>(&'a self, request: &'a SendRequest) -> SendCall<'a> {
        Box::pin(async move {
            match self
                .ops
                .invoke(SEND_OP, params(request), Instant::now() + INVOKE_DEADLINE)
                .await
            {
                Ok(reply) => outcome(reply),
                Err(OpError::OpFailed(text)) => Err(SendError::Raised(text)),
                Err(OpError::Deadline) => Err(SendError::Unknown),
                Err(
                    OpError::NotServing
                    | OpError::UnknownCommand
                    | OpError::Unwritten
                    | OpError::Channel
                    | OpError::Inadmissible,
                ) => Err(SendError::Unavailable),
            }
        })
    }
}

/// Every key the op declares, always present: the worker refuses any other key set.
fn params(request: &SendRequest) -> Value {
    match request {
        SendRequest::Message {
            channel_name,
            content,
            session_id,
            metadata,
            callback_project_id,
        } => {
            let mut metadata = metadata.clone();
            if let Some(project) = callback_project_id
                && let Some(keyboard_metadata) = metadata
                    .as_mut()
                    .filter(|metadata| metadata.contains_key("inline_keyboard"))
            {
                keyboard_metadata.insert("callback_project_id".to_owned(), json!(project));
            }
            json!({
                "mode": "message",
                "channel_name": channel_name,
                "content": content,
                "session_id": session_id,
                "metadata": metadata,
                "conversation_id": null,
                "content_type": null,
            })
        }
        SendRequest::Proactive {
            channel_name,
            conversation_id,
            content,
            content_type,
        } => json!({
            "mode": "proactive",
            "channel_name": channel_name,
            "content": content,
            "session_id": null,
            "metadata": null,
            "conversation_id": conversation_id,
            "content_type": content_type,
        }),
    }
}

/// Read the tagged reply. Anything outside its shapes is unreadable, so the outcome is unknown.
fn outcome(reply: Value) -> Result<SendOutcome, SendError> {
    let Value::Object(mut reply) = reply else {
        return Err(SendError::Unknown);
    };
    let text = |reply: &Map<String, Value>, key: &str| match reply.get(key) {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    let message = |reply: &mut Map<String, Value>| match reply.remove("message") {
        Some(Value::Object(message)) => Ok(message),
        _ => Err(SendError::Unknown),
    };
    match reply.get("outcome").and_then(Value::as_str) {
        Some("sent") => message(&mut reply).map(SendOutcome::Sent),
        Some("failed") => {
            let error = match reply.get("error") {
                Some(Value::String(error)) => Some(error.clone()),
                Some(Value::Null) | None => None,
                Some(_) => return Err(SendError::Unknown),
            };
            Ok(SendOutcome::Failed {
                message: message(&mut reply)?,
                error,
            })
        }
        Some("not_found") => text(&reply, "error")
            .map(SendOutcome::NotFound)
            .ok_or(SendError::Unknown),
        Some("invalid") => match (text(&reply, "error"), text(&reply, "error_type")) {
            (Some(error), Some(error_type)) => Ok(SendOutcome::Invalid { error, error_type }),
            _ => Err(SendError::Unknown),
        },
        Some("unavailable") => Err(SendError::Unavailable),
        _ => Err(SendError::Unknown),
    }
}
