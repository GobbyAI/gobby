//! Reply budget for ordinary wrapper calls. Admitted work keeps its own lifetime.

use std::fmt;
use std::io::{self, Write};
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::http::Response;
use gobby_core::family::FamilyContext;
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
const SLOW: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Phases {
    context_done: Option<Instant>,
    dispatched: Option<Instant>,
    result_known: Option<Instant>,
    reply: Option<Value>,
}

pub(super) struct RequestBudget {
    call_id: Uuid,
    start: Instant,
    deadline: Option<Instant>,
    phases: Mutex<Phases>,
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
    pub(super) fn new(call_id: &str, start: Instant, ordinary: bool) -> Option<Self> {
        Some(Self {
            call_id: Uuid::parse_str(call_id).ok()?,
            start,
            deadline: ordinary.then_some(start + REPLY_BUDGET),
            phases: Mutex::new(Phases::default()),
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

    pub(super) fn dispatched(&self) {
        self.phases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dispatched = Some(Instant::now());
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
        let completion_ms = phases.result_known.map(|start| ms(start, now));
        tracing::info!(target: "gobby.mcp", call_id = %self.call_id, outcome, deadline,
            elapsed_ms = elapsed.as_secs_f64() * 1000.0,
            context_ms, ?before_ms, ?dispatch_ms, ?completion_ms, "MCP request timing");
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
