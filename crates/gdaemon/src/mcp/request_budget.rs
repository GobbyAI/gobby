//! Reply budget for ordinary wrapper calls. Admitted work keeps its own lifetime.

use std::fmt;
use std::io::{self, Write};
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::http::Response;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::cancel::{Registry, Scope};
use super::compat_client::REQUEST_MAX_BYTES;
use super::rest_shapes::{self, Counter};

#[derive(Clone, Copy)]
struct ReplyOutcome {
    label: &'static str,
    success: bool,
    deadline: bool,
}

pub(super) fn tag_reply(shaped: &Value) -> Response<Body> {
    let success = shaped.get("success") == Some(&Value::Bool(true));
    let label = if success { "succeeded" } else { "failed" };
    tagged(
        shaped,
        ReplyOutcome {
            label,
            success,
            deadline: false,
        },
    )
}

fn tagged(shaped: &Value, outcome: ReplyOutcome) -> Response<Body> {
    let mut response = rest_shapes::ok(shaped);
    response.extensions_mut().insert(outcome);
    response
}

pub(super) fn pre_dispatch_reply(
    registry: &Registry,
    registration: Option<(&Scope, &str)>,
    server: &str,
    tool: &str,
) -> Value {
    if registration.is_none_or(|(scope, id)| registry.cancel(scope, id)) {
        failure(
            "DEADLINE_EXCEEDED",
            "the request deadline expired before tool dispatch",
            server,
            tool,
        )
    } else {
        dispatch_unknown(server, tool)
    }
}

pub(super) fn tag_deadline(body: &Value) -> Response<Body> {
    let label = match body.get("error_code").and_then(Value::as_str) {
        Some("DEADLINE_EXCEEDED") => "DEADLINE_EXCEEDED",
        Some("RESULT_PENDING") => "RESULT_PENDING",
        _ => "DISPATCH_UNKNOWN",
    };
    tagged(
        body,
        ReplyOutcome {
            label,
            success: false,
            deadline: true,
        },
    )
}

fn dispatch_unknown(server: &str, tool: &str) -> Value {
    failure(
        "DISPATCH_UNKNOWN",
        "the call may have run; do not retry without verifying its outcome",
        server,
        tool,
    )
}

fn failure(code: &str, message: &str, server: &str, tool: &str) -> Value {
    json!({
        "success": false, "error_code": code, "error": message,
        "server_name": server, "tool_name": tool,
    })
}

pub(super) fn account_reply(
    context: &FamilyContext,
    response: &Response<Body>,
    budget: Option<&RequestBudget>,
) {
    rest_shapes::count(context, Counter::Total);
    let tag = response.extensions().get::<ReplyOutcome>();
    let (label, deadline) = if let Some(tag) = tag {
        let counter = if tag.success {
            Counter::Succeeded
        } else {
            Counter::Failed
        };
        rest_shapes::count(context, counter);
        (tag.label, tag.deadline)
    } else if response.status().is_server_error() {
        rest_shapes::count(context, Counter::Failed);
        ("failed", false)
    } else if response.status().is_success() {
        ("answered", false)
    } else {
        ("refused", false)
    };
    if let Some(budget) = budget {
        budget.report(label, deadline);
    }
}

// Leave time for HTTP framing and delivery inside the ordinary wrapper's 30 seconds.
const REPLY_BUDGET: Duration = Duration::from_secs(28);
const PREPARE_REPLY_RESERVE: Duration = Duration::from_secs(3);
pub(super) const SLOW: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Phases {
    context_done: Option<Instant>,
    dispatched: Option<Instant>,
    operation: Option<OperationTiming>,
    dispatched_names: Option<(String, String)>,
    result_known: Option<Instant>,
    reply: Option<Value>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DispatchPhase {
    NativeHandler,
    ProxyResponse,
}

struct OperationTiming {
    phase: DispatchPhase,
    started: Instant,
    finished: Option<Instant>,
}

pub(super) struct NativeCallMetrics<'a> {
    pub pool: Option<&'a Pool>,
    pub budget: Option<&'a RequestBudget>,
}

impl<'a> From<Option<&'a Pool>> for NativeCallMetrics<'a> {
    fn from(pool: Option<&'a Pool>) -> Self {
        Self { pool, budget: None }
    }
}

pub(super) async fn observe<T>(
    budget: Option<&RequestBudget>,
    phase: DispatchPhase,
    future: impl Future<Output = T>,
) -> T {
    let Some(budget) = budget else {
        return future.await;
    };
    budget.operation_started(phase);
    let result = future.await;
    budget.operation_finished();
    result
}

pub(super) struct RequestBudget {
    call_id: Uuid,
    start: Instant,
    deadline: Option<Instant>,
    requested_names: (String, String),
    phases: Mutex<Phases>,
    pub(super) failure_attempt: std::sync::OnceLock<
        std::sync::Arc<crate::front_door::hook_runtime::pre_dispatch_failure::FailureAttempt>,
    >,
}

impl fmt::Debug for RequestBudget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestBudget")
            .field("call_id", &self.call_id)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

enum Deadline {
    BeforeDispatch,
    DispatchUnknown,
    ResultPending,
    Known(Value),
}

impl RequestBudget {
    pub(super) fn new(
        call_id: &str,
        start: Instant,
        ordinary: bool,
        server: &str,
        tool: &str,
    ) -> Option<Self> {
        Some(Self {
            call_id: Uuid::parse_str(call_id).ok()?,
            start,
            deadline: ordinary.then_some(start + REPLY_BUDGET),
            requested_names: (log_name(server).to_owned(), log_name(tool).to_owned()),
            phases: Mutex::new(Phases::default()),
            failure_attempt: std::sync::OnceLock::new(),
        })
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(super) fn prepare_reply_at(&self) -> Option<Instant> {
        self.deadline
            .filter(|deadline| *deadline > Instant::now())
            .map(|deadline| deadline - PREPARE_REPLY_RESERVE)
    }

    pub(super) fn context_done(&self) {
        self.phases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .context_done = Some(Instant::now());
    }

    pub(super) fn dispatched(&self, server: &str, tool: &str) {
        let names = (log_name(server), log_name(tool));
        let mut phases = self.phases.lock().unwrap_or_else(|e| e.into_inner());
        phases.dispatched = Some(Instant::now());
        if names.0 != self.requested_names.0 || names.1 != self.requested_names.1 {
            phases.dispatched_names = Some((names.0.to_owned(), names.1.to_owned()));
        }
    }

    fn operation_started(&self, phase: DispatchPhase) {
        let mut phases = self.phases.lock().unwrap_or_else(|e| e.into_inner());
        phases.operation = Some(OperationTiming {
            phase,
            started: Instant::now(),
            finished: None,
        });
    }

    fn operation_finished(&self) {
        let mut phases = self.phases.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(operation) = &mut phases.operation {
            operation.finished = Some(Instant::now());
        }
    }

    pub(super) fn result_known(&self) {
        self.phases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .result_known = Some(Instant::now());
    }

    pub(super) fn publish_reply(&self, value: &Value, tool_result: bool) {
        if self.deadline.is_none() || serde_json::to_writer(ReplySize(0), value).is_err() {
            return;
        }
        let reply = rest_shapes::shape(value.clone(), tool_result);
        if serde_json::to_writer(ReplySize(0), &reply).is_ok() {
            self.phases.lock().unwrap_or_else(|e| e.into_inner()).reply = Some(reply);
        }
    }

    fn expired(&self) -> Deadline {
        let mut phases = self.phases.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reply) = phases.reply.take() {
            Deadline::Known(reply)
        } else if phases.result_known.is_some() {
            Deadline::ResultPending
        } else if phases.dispatched.is_some() {
            Deadline::DispatchUnknown
        } else {
            Deadline::BeforeDispatch
        }
    }

    pub(super) fn reply_at_deadline(
        &self,
        registry: &Registry,
        registration: Option<(&Scope, &str)>,
        server: &str,
        tool: &str,
    ) -> Response<Body> {
        if let Some(attempt) = self.failure_attempt.get() {
            attempt
                .offer(crate::front_door::hook_runtime::pre_dispatch_failure::FailureKind::Elapsed);
        }
        let reply = match self.expired() {
            Deadline::Known(reply) => {
                let success = reply.get("success") == Some(&Value::Bool(true));
                return tagged(
                    &reply,
                    ReplyOutcome {
                        label: "known_result",
                        success,
                        deadline: true,
                    },
                );
            }
            Deadline::BeforeDispatch => pre_dispatch_reply(registry, registration, server, tool),
            Deadline::ResultPending => failure(
                "RESULT_PENDING",
                "the tool returned, but its response could not be prepared before the deadline",
                server,
                tool,
            ),
            Deadline::DispatchUnknown => dispatch_unknown(server, tool),
        };
        tag_deadline(&reply)
    }

    pub(super) fn report(&self, outcome: &'static str, deadline: bool) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.start);
        if !deadline && elapsed < SLOW {
            return;
        }
        let phases = self.phases.lock().unwrap_or_else(|e| e.into_inner());
        let ms =
            |from: Instant, to: Instant| to.saturating_duration_since(from).as_secs_f64() * 1000.0;
        let context_ms = ms(self.start, phases.context_done.unwrap_or(now));
        let before_ms = phases
            .context_done
            .map(|start| ms(start, phases.dispatched.unwrap_or(now)));
        let dispatch_ms = phases
            .dispatched
            .map(|start| ms(start, phases.result_known.unwrap_or(now)));
        // Queue time includes submission setup up to the first handler or exchange poll.
        let dispatch_queue_ms = phases.dispatched.map(|start| {
            let end = phases
                .operation
                .as_ref()
                .map(|operation| operation.started)
                .or(phases.result_known)
                .unwrap_or(now);
            ms(start, end.min(now))
        });
        let operation_ms = |phase| {
            phases
                .operation
                .as_ref()
                .filter(|operation| operation.phase == phase)
                .map(|operation| {
                    ms(
                        operation.started,
                        operation.finished.unwrap_or(now).min(now),
                    )
                })
        };
        let native_handler_ms = operation_ms(DispatchPhase::NativeHandler);
        let proxy_response_ms = operation_ms(DispatchPhase::ProxyResponse);
        let completion_ms = phases.result_known.map(|start| ms(start, now));
        let (server, tool) = phases
            .dispatched_names
            .as_ref()
            .unwrap_or(&self.requested_names);
        tracing::info!(target: "gobby.mcp", call_id = %self.call_id, outcome, deadline,
            server_name = %server, tool_name = %tool,
            elapsed_ms = elapsed.as_secs_f64() * 1000.0,
            context_ms, ?before_ms, ?dispatch_ms, ?dispatch_queue_ms,
            ?native_handler_ms, ?proxy_response_ms, ?completion_ms, "MCP request timing");
    }
}

fn log_name(name: &str) -> &str {
    if !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        name
    } else {
        "<unavailable>"
    }
}

struct ReplySize(usize);

impl Write for ReplySize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        if self.0 > REQUEST_MAX_BYTES {
            return Err(io::Error::other(
                "MCP reply exceeds the deadline reply size bound",
            ));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) async fn assert_known_cutoff_wire(
    attempt: std::sync::Arc<crate::front_door::hook_runtime::pre_dispatch_failure::FailureAttempt>,
    failure: &Value,
) -> anyhow::Result<()> {
    let budget = RequestBudget::new(
        &Uuid::new_v4().to_string(),
        Instant::now() - REPLY_BUDGET,
        true,
        "fixture-tool",
        "service",
    )
    .expect("valid versioned request");
    budget
        .failure_attempt
        .set(attempt)
        .expect("only one admitted attempt");
    budget.publish_reply(failure, false);
    let response = budget.reply_at_deadline(&Registry::new(), None, "fixture-tool", "service");
    let expected = tag_reply(&rest_shapes::shape(failure.clone(), false));
    anyhow::ensure!(response.status() == expected.status());
    let actual = axum::body::to_bytes(response.into_body(), 4096).await?;
    let expected = axum::body::to_bytes(expected.into_body(), 4096).await?;
    anyhow::ensure!(actual == expected);
    Ok(())
}
