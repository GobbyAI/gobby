//! A tool call that Python serves and that takes the door's slow threshold or longer is
//! logged once with its server, tool, elapsed time, status and route, whether or not it
//! carries a call id. The event carries exactly those fields: no arguments, results,
//! headers or addresses.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tracing::field::{Field, Visit};
use tracing::{Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

use super::{AGENT_SESSION, Reply, Req, ok};
use crate::common::rest_fixture::{
    Ctx, DISPATCH_PROJECT, Ep, Fixture, Hub, NATIVE, REMOTE, SIGNING_KEY, agent_bearer, ticketed,
};

const LINE: &str = "MCP tool call relay timing";
/// Past the door's 5 s slow threshold.
const SLOW_ANSWER: Duration = Duration::from_millis(5_300);
const PRIVATE_ARGUMENT: &str = "fixture-private-argument";
const PRIVATE_RESULT: &str = "fixture-private-result";
/// A delivered tool name whose quote and newline a raw log line would carry through.
const FORGING_TOOL: &str = "remote_tool\" route=forged\nINFO forged line";
const FIELDS: [&str; 6] = [
    "message",
    "relay_ms",
    "route",
    "server_name",
    "status",
    "tool_name",
];

/// One captured event: its target, level and every field as recorded.
#[derive(Clone, Debug)]
struct Event {
    target: String,
    level: Level,
    fields: BTreeMap<String, String>,
}

#[derive(Default)]
struct Fields(BTreeMap<String, String>);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<Event>>>);

impl<S: Subscriber> Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0.lock().expect("the captured events").push(Event {
            target: event.metadata().target().to_owned(),
            level: *event.metadata().level(),
            fields: fields.0,
        });
    }
}

impl Captured {
    /// Every relay timing event captured so far.
    fn timings(&self) -> Vec<Event> {
        let events = self.0.lock().expect("the captured events");
        events
            .iter()
            .filter(|event| event.fields.get("message").map(String::as_str) == Some(LINE))
            .cloned()
            .collect()
    }

    fn one_timing(&self) -> Event {
        let timings = self.timings();
        let [timing] = timings.as_slice() else {
            panic!("expected one relay timing event, saw {timings:?}");
        };
        timing.clone()
    }
}

/// Captures this thread's events; the door serves the request on the thread that blocks
/// on it.
fn capture() -> (Captured, tracing::subscriber::DefaultGuard) {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    (captured, tracing::subscriber::set_default(subscriber))
}

/// The event is the door's INFO line with exactly the five fields and its message. The
/// names are caller text, so each is recorded quoted and escaped, as Debug renders it.
fn assert_timing(event: &Event, server: &str, tool: &str, status: u16, route: &str) {
    assert_eq!(event.target, "gobby.mcp", "{event:?}");
    assert_eq!(event.level, Level::INFO, "{event:?}");
    let names: Vec<&str> = event.fields.keys().map(String::as_str).collect();
    assert_eq!(names, FIELDS, "{event:?}");
    let field = |name: &str| event.fields[name].as_str();
    assert_eq!(field("server_name"), format!("{server:?}"));
    assert_eq!(field("tool_name"), format!("{tool:?}"));
    assert_eq!(field("status"), status.to_string());
    assert_eq!(field("route"), route);
    let elapsed: f64 = field("relay_ms")
        .parse()
        .unwrap_or_else(|_| panic!("relay_ms must be a number: {event:?}"));
    assert!(
        elapsed >= 5_000.0,
        "relay_ms below the threshold: {event:?}"
    );
}

/// No recorded value carries the argument, the result, the caller's credential or an
/// address.
fn assert_private_text_absent(event: &Event, extra: &[&str]) {
    for value in event.fields.values() {
        for private in [PRIVATE_ARGUMENT, PRIVATE_RESULT, "127.0.0.1"]
            .iter()
            .chain(extra)
        {
            assert!(
                !value.contains(private),
                "the event leaks {private}: {event:?}"
            );
        }
    }
}

/// A pass-running call with no session is relayed whole to Python, which answers late
/// with an error status and a body carrying the result sentinel.
#[test]
fn a_slow_relayed_call_logs_its_server_tool_time_status_and_route_once() {
    let hub = Hub::start();
    let (captured, _guard) = capture();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.context(Ctx::Session(None));
        fixture.relay_late(SLOW_ANSWER);
        let body = json!({"error": PRIVATE_RESULT});
        fixture.route("POST /api/mcp/tools/call", 502, body.clone());
        let request =
            Req::call(NATIVE, "native_tool", json!({"input": PRIVATE_ARGUMENT})).wrapped();
        let reply = fixture.send(&request).await;
        assert_eq!(reply, Reply { status: 502, body });
    });
    let event = captured.one_timing();
    assert_timing(&event, NATIVE, "native_tool", 502, "relay");
    assert_private_text_absent(&event, &[]);
}

/// An external server's call is dispatched natively to the endpoint, behind which Python
/// answers late; the time runs until that answer has fully arrived. Its delivered tool
/// name carries a quote and a newline, which the event records escaped.
#[test]
fn a_slow_external_call_dispatched_natively_logs_route_native() {
    let hub = Hub::start();
    let (captured, _guard) = capture();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let result = json!({"success": true, "detail": PRIVATE_RESULT});
        fixture.endpoint(Ep::Late(SLOW_ANSWER, result.clone()));
        let request = Req::call(REMOTE, FORGING_TOOL, json!({"input": PRIVATE_ARGUMENT}));
        let reply = fixture.send(&request).await;
        assert_eq!(reply, ok(result));
        assert_eq!(fixture.log.events(), ["context", "endpoint"]);
        assert_eq!(fixture.log.sends()[0]["tool_name"], FORGING_TOOL);
    });
    let event = captured.one_timing();
    assert_timing(&event, REMOTE, FORGING_TOOL, 200, "native");
    assert!(!event.fields["tool_name"].contains('\n'), "{event:?}");
    assert_private_text_absent(&event, &[]);
}

/// Fast calls on either route log nothing.
#[test]
fn a_fast_call_on_either_route_logs_no_relay_timing() {
    let hub = Hub::start();
    let (captured, _guard) = capture();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        fixture.context(Ctx::Session(None));
        let body = json!({"success": true, "via": "python"});
        fixture.route("POST /api/mcp/tools/call", 200, body.clone());
        let request = Req::call(NATIVE, "native_tool", json!({})).wrapped();
        let reply = fixture.send(&request).await;
        assert_eq!(reply, ok(body));

        let result = json!({"success": true});
        fixture.endpoint(Ep::Echo(DISPATCH_PROJECT, result.clone()));
        let reply = fixture
            .send(&Req::call(REMOTE, "remote_tool", json!({})))
            .await;
        assert_eq!(reply, ok(result));
    });
    assert_eq!(captured.timings().len(), 0, "{:?}", captured.timings());
}

/// The per-tool row names the call by its path. An agent's slow call there records the
/// names alone: not the argument, the result, the agent's token or an address.
#[test]
fn a_slow_per_tool_call_logs_its_path_names_and_no_private_text() {
    let hub = Hub::start();
    let (captured, _guard) = capture();
    let bearer = agent_bearer(&SIGNING_KEY);
    let token = bearer
        .strip_prefix("Bearer ")
        .expect("an agent bearer")
        .to_owned();
    hub.runtime.block_on(async {
        let fixture = Fixture::new(&hub).await;
        let arguments = json!({"input": PRIVATE_ARGUMENT});
        // An agent's call runs the pass: its context names the agent's session, and the
        // worker allows the before phase for it.
        fixture.context(Ctx::Session(Some(AGENT_SESSION)));
        let mut decided = ticketed(REMOTE, "remote_tool", arguments.clone());
        decided["effective_session_id"] = json!(AGENT_SESSION);
        fixture.decide(decided);
        let result = json!({"success": true, "detail": PRIVATE_RESULT});
        fixture.endpoint(Ep::Late(SLOW_ANSWER, result.clone()));
        let request = Req::per_tool(REMOTE, "remote_tool", arguments).agent();
        let reply = fixture.send(&request).await;
        assert_eq!(reply, ok(result));
        assert_eq!(
            fixture.log.events(),
            ["context", "op before", "endpoint", "op after"]
        );
    });
    let event = captured.one_timing();
    assert_timing(&event, REMOTE, "remote_tool", 200, "native");
    assert_private_text_absent(&event, &[token.as_str(), "Bearer"]);
}
