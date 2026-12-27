//! Throwaway D75 handoff delivery hops into Python (S3-DELETE deletes this file).
//!
//! At flip A Python owns staged handoff delivery and its claim. A native hook that decides
//! a hop is needed asks Python through the one allow-listed `handoff_delivery` worker op.
//! Every hop is infallible: a failed or lost hop logs one fixed warning, and the hook
//! still answers.

use std::{sync::Arc, time::Duration};

use serde_json::{Map, Value, json};
use tokio::time::Instant;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookEvent;

use super::provider_recovery::WakeBinding;
use crate::front_door::hook_execution::lanes::WorkerHandoff;
use crate::lifecycle::{
    worker_handshake::WorkerChannel,
    worker_ops::{QUEUE_FULL, WorkerOps},
};

/// The one warning a failed hop logs, unless a full queue refused it; it never carries the
/// worker's error text.
pub const HOP_FAILED_WARNING: &str = "Python handoff delivery hop did not complete";

/// The `set_handoff` result keys Python's completion classifier reads.
const RESULT_KEYS: [&str; 5] = [
    "handoff_staged",
    "delivery_pending",
    "session_id",
    "attempt_id",
    "clear_session",
];

/// The tool outcome keys Python's outcome reader reads.
const OUTCOME_KEYS: [&str; 3] = ["status", "exit_code", "provenance"];

/// The longest a hop may hold its hook.
const HOP_DEADLINE: Duration = Duration::from_secs(5);

pub struct WorkerOpsHandoff<'a, C> {
    pub pool: &'a Pool,
    pub worker: &'a WorkerOps<C>,
    pub deadline: Instant,
}

impl<C: WorkerChannel + Send + 'static> WorkerOpsHandoff<'_, C> {
    /// T17: a successful `set_handoff` completion on AFTER_TOOL.
    pub async fn after_tool(&self, binding: WakeBinding<'_>, event: &HookEvent) {
        let name = |key: &str| {
            event
                .data
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let tool = [
            Value::String(name("mcp_server")),
            Value::String(name("mcp_tool")),
            project_tool_output(event.data.get("tool_output")),
            Value::Object(pick(event.data.get("tool_outcome"), &OUTCOME_KEYS)),
        ];
        self.hop("after_tool", binding, tool).await;
    }

    /// A22: a STOP that may recover a staged delivery whose AFTER_TOOL never came.
    pub async fn stop(&self, binding: WakeBinding<'_>) {
        self.hop("stop", binding, no_tool()).await;
    }

    /// M8: a confirmed compact boundary.
    pub async fn compact_boundary(&self, binding: WakeBinding<'_>) {
        self.hop("compact_boundary", binding, no_tool()).await;
    }

    /// A27: watch a Codex compact that no handoff dispatch submitted.
    pub async fn codex_compact_watch(&self, binding: WakeBinding<'_>) {
        self.hop("codex_compact_watch", binding, no_tool()).await;
    }

    /// Send one request; anything but a bool reply logs the fixed warning, except a full queue,
    /// which the worker call has already logged. No retry once the request is sent.
    async fn hop(&self, entry: &str, binding: WakeBinding<'_>, tool: [Value; 4]) {
        let [mcp_server, mcp_tool, tool_output, tool_outcome] = tool;
        let deadline = self.deadline.min(Instant::now() + HOP_DEADLINE);
        let params = json!({
            "entry": entry,
            "session_id": binding.session,
            "machine_id": binding.scope.machine_id,
            "project_id": binding.scope.project_id,
            "source": binding.source,
            "external_id": binding.external_id,
            "mcp_server": mcp_server,
            "mcp_tool": mcp_tool,
            "tool_output": tool_output,
            "tool_outcome": tool_outcome,
        });
        let answered_or_logged = if let Some(worker) = self.worker.under_lease(self.pool).current()
        {
            match worker.invoke_handoff_delivery(params, deadline).await {
                Ok(reply) => reply.is_boolean(),
                Err((_, class)) => class == QUEUE_FULL,
            }
        } else {
            false
        };
        if !answered_or_logged {
            tracing::warn!("{HOP_FAILED_WARNING}");
        }
    }
}

/// The lanes port: each entry is one hop.
impl<C: WorkerChannel + Send + Sync + 'static> WorkerHandoff for WorkerOpsHandoff<'_, C> {
    fn after_tool<'a>(&'a self, binding: WakeBinding<'a>, event: &'a HookEvent) -> BoxFut<'a, ()> {
        Box::pin(WorkerOpsHandoff::after_tool(self, binding, event))
    }

    fn stop<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(WorkerOpsHandoff::stop(self, binding))
    }

    fn compact_boundary<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(WorkerOpsHandoff::compact_boundary(self, binding))
    }

    fn codex_compact_watch<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(WorkerOpsHandoff::codex_compact_watch(self, binding))
    }
}

/// The owned lanes port, built once and held as `Arc<dyn WorkerHandoff>`. Each hop
/// takes its deadline when it starts, from the same budget as the borrowed form.
pub struct OwnedWorkerHandoff<C> {
    pub pool: Arc<Pool>,
    pub worker: WorkerOps<C>,
}

impl<C: WorkerChannel + Send + Sync + 'static> OwnedWorkerHandoff<C> {
    fn hop(&self) -> WorkerOpsHandoff<'_, C> {
        WorkerOpsHandoff {
            pool: &self.pool,
            worker: &self.worker,
            deadline: Instant::now() + HOP_DEADLINE,
        }
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> WorkerHandoff for OwnedWorkerHandoff<C> {
    fn after_tool<'a>(&'a self, binding: WakeBinding<'a>, event: &'a HookEvent) -> BoxFut<'a, ()> {
        Box::pin(async move { self.hop().after_tool(binding, event).await })
    }

    fn stop<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move { self.hop().stop(binding).await })
    }

    fn compact_boundary<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move { self.hop().compact_boundary(binding).await })
    }

    fn codex_compact_watch<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move { self.hop().codex_compact_watch(binding).await })
    }
}

fn no_tool() -> [Value; 4] {
    [Value::Null, Value::Null, Value::Null, Value::Null]
}

/// The object's `keys` that are present; an absent or non-object value picks nothing.
fn pick(value: Option<&Value>, keys: &[&str]) -> Map<String, Value> {
    let Some(Value::Object(object)) = value else {
        return Map::new();
    };
    keys.iter()
        .filter_map(|key| {
            object
                .get(*key)
                .map(|found| ((*key).to_owned(), found.clone()))
        })
        .collect()
}

/// The `call_tool` envelope keeps `success` and the result keys; a bare result keeps
/// its result keys; anything that is not an object is null.
fn project_tool_output(output: Option<&Value>) -> Value {
    let Some(Value::Object(object)) = output else {
        return Value::Null;
    };
    let Some(result) = object.get("result").filter(|result| result.is_object()) else {
        return Value::Object(pick(output, &RESULT_KEYS));
    };
    let mut envelope = Map::new();
    if let Some(success) = object.get("success") {
        envelope.insert("success".into(), success.clone());
    }
    envelope.insert(
        "result".into(),
        Value::Object(pick(Some(result), &RESULT_KEYS)),
    );
    Value::Object(envelope)
}

#[cfg(test)]
mod tests;
