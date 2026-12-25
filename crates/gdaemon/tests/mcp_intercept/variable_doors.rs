//! The variable doors: a call naming a closed tool (`set_variable`, `apply_persona`,
//! `apply_agent_definition`) while that tool's door is Native is refused when it fails a
//! native condition, and never relayed; and native hook ingress is admitted only while
//! every door is Native and the listener's native parts are bound. `gobby-workflows`
//! serves no `set_variable`, so no door waits on it, and a call naming it is closed by the
//! tool's name.

use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::mcp::variable_doors::{Door, DoorRefusal, Wiring, admits};

use super::*;

/// The sessions-family routes of the two HTTP doors.
const HTTP_DOORS: [&str; 2] = [
    "/api/sessions/4b000000-0000-4000-8000-0000000000aa/variables/set",
    "/api/sessions/4b000000-0000-4000-8000-0000000000aa/dirty-path-approvals",
];

/// The MCP session of a request no entry holds.
const UNHELD_SESSION: &str = "fixture-session-unheld";

/// The answer text of a closed tool's refusal.
fn refusal(tool: &str) -> String {
    format!("Error: {tool} is native and this call cannot be served natively")
}

/// A `tools/call` naming `name` directly, with `arguments` written as text.
fn raw_direct(id: u64, name: &str, arguments: &str) -> Probe {
    Probe::post(&Value::Null).raw(
        format!(
            r#"{{"jsonrpc": "2.0", "id": {id}, "method": "tools/call", "params": {{"name": "{name}", "arguments": {arguments}}}}}"#
        )
        .as_bytes(),
    )
}

/// One reading of a call naming `tool` on `server` that fails a native condition, with
/// the ping answer its probe gets.
struct Reading {
    label: &'static str,
    probe: Probe,
    ping: Ping,
}

/// A reading before its request id is known: its label, its request for an id, and its
/// ping answer.
type PendingReading = (&'static str, Box<dyn Fn(u64) -> Probe>, Ping);

/// Every reading the closure covers for `tool` on `server`, numbered from `first`.
fn readings(first: u64, server: &str, tool: &str) -> Vec<(u64, Reading)> {
    let route = || json!({"server_name": server, "tool_name": tool});
    let wrapper_with = |extra: Value| {
        let mut arguments = route();
        arguments["arguments"] = json!({});
        arguments["session_id"] = json!(CALLER_REF);
        for (key, value) in extra.as_object().into_iter().flatten() {
            if value.is_null() {
                arguments
                    .as_object_mut()
                    .expect("wrapper arguments")
                    .remove(key);
            } else {
                arguments[key] = value.clone();
            }
        }
        arguments
    };
    let nested =
        |inner: Value| json!({"session_id": CALLER_REF, "arguments": routed(server, tool, inner)});
    let text_route = |extra: &str| {
        format!(r#"{{"server_name": "{server}", "tool_name": "{tool}", "x": {extra}}}"#)
    };
    let mut rows: Vec<PendingReading> = Vec::new();
    for (label, extra) in [
        ("(i) wrapper session_id not text", json!({"session_id": 7})),
        ("(i) wrapper project_id not text", json!({"project_id": 7})),
        ("(i) wrapper intent not text", json!({"intent": [7]})),
        (
            "(v) wrapper server alias",
            json!({"server_name": SERVER_ALIAS}),
        ),
        (
            "(v) wrapper unknown server",
            json!({"server_name": "fixture-unknown-server"}),
        ),
        ("wrapper without session_id", json!({"session_id": null})),
        (
            "wrapper session resolving to nothing",
            json!({"session_id": "#999"}),
        ),
    ] {
        let arguments = wrapper_with(extra);
        rows.push((
            label,
            Box::new(move |id| Probe::post(&call_tool(id, arguments.clone()))),
            Ping::Result,
        ));
    }
    let arguments = wrapper_with(json!({}));
    rows.push((
        "wrapper whose probe fails",
        Box::new(move |id| Probe::post(&call_tool(id, arguments.clone()))),
        Ping::NotFound,
    ));
    for (label, inner) in [
        (
            "(ii) nested route with unreadable arguments",
            json!({"arguments": 5}),
        ),
        ("(iii) nested args alias alone", json!({"args": 5})),
        (
            "(iii) nested args alias beside null arguments",
            json!({"arguments": null, "args": 5}),
        ),
    ] {
        let parameters = nested(inner);
        rows.push((
            label,
            Box::new(move |id| Probe::post(&call_tool(id, parameters.clone()))),
            Ping::Result,
        ));
    }
    for (label, extra) in [
        ("(iv) text arguments carrying -0", "-0"),
        ("(iv) text arguments carrying NaN", "NaN"),
    ] {
        let parameters = json!({"session_id": CALLER_REF, "arguments": text_route(extra)});
        rows.push((
            label,
            Box::new(move |id| Probe::post(&call_tool(id, parameters.clone()))),
            Ping::Result,
        ));
    }
    let wrapper_float = format!(
        r#"{{"server_name": "{server}", "tool_name": "{tool}", "session_id": "{CALLER_REF}", "arguments": {{"x": -0}}}}"#
    );
    rows.push((
        "(vi) wrapper argument -0",
        Box::new(move |id| {
            Probe::post(&Value::Null).raw(
                format!(
                    r#"{{"jsonrpc": "2.0", "id": {id}, "method": "tools/call", "params": {{"name": "call_tool", "arguments": {wrapper_float}}}}}"#
                )
                .as_bytes(),
            )
        }),
        Ping::Result,
    ));
    let direct = tool.to_owned();
    rows.push((
        "(vi) direct argument -0",
        Box::new(move |id| {
            raw_direct(
                id,
                &direct,
                &format!(r#"{{"session_id": "{CALLER_REF}", "x": -0}}"#),
            )
        }),
        Ping::Result,
    ));
    let direct = tool.to_owned();
    rows.push((
        "(vii) direct arguments not an object",
        Box::new(move |id| raw_direct(id, &direct, "5")),
        Ping::Result,
    ));
    let direct_rows: [(&'static str, &'static str); 2] = if tool == "set_variable" {
        [
            (
                "(viii) direct shortcut without session_id",
                r#"{"name": "fixture_flag", "value": 1}"#,
            ),
            (
                "(viii) direct shortcut session_id not text",
                r#"{"session_id": 7, "name": "fixture_flag", "value": 1}"#,
            ),
        ]
    } else {
        [
            ("direct name", r##"{"session_id": "#7"}"##),
            ("direct name without arguments", "null"),
        ]
    };
    for (label, arguments) in direct_rows {
        let direct = tool.to_owned();
        rows.push((
            label,
            Box::new(move |id| raw_direct(id, &direct, arguments)),
            Ping::Result,
        ));
    }
    numbered(first, rows)
}

/// The route of a call to `tool` on `server`, with the keys of `inner` added.
fn routed(server: &str, tool: &str, inner: Value) -> Value {
    let mut payload = json!({"server_name": server, "tool_name": tool});
    for (key, value) in inner.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    payload
}

/// The readings whose route only the wrapper's `args` alias carries, as an object or as
/// text.
fn alias_rows(server: &str, tool: &str) -> Vec<PendingReading> {
    let unreadable = routed(server, tool, json!({"arguments": 5}));
    let nesting_args = routed(server, tool, json!({"args": 5}));
    let alias = |args: Value| json!({"session_id": CALLER_REF, "args": args});
    let text = |payload: &Value| Value::String(payload.to_string());
    let mut beside_null = alias(unreadable.clone());
    beside_null["arguments"] = Value::Null;
    let mut rows: Vec<PendingReading> = Vec::new();
    for (label, parameters) in [
        (
            "(ix) wrapper args alias as an object",
            alias(unreadable.clone()),
        ),
        ("(ix) wrapper args alias as text", alias(text(&unreadable))),
        ("(ix) wrapper args alias beside null arguments", beside_null),
        (
            "(ix) wrapper args alias nesting args",
            alias(nesting_args.clone()),
        ),
        (
            "(ix) wrapper args alias as text nesting args",
            alias(text(&nesting_args)),
        ),
    ] {
        rows.push((
            label,
            Box::new(move |id| Probe::post(&call_tool(id, parameters.clone()))),
            Ping::Result,
        ));
    }
    rows
}

/// A call to `tool` on `server` whose route is readable but whose body is not UTF-8: one
/// target-argument string carries the byte 0xFF.
fn not_utf8(id: u64, server: &str, tool: &str) -> Probe {
    let mut body = format!(
        r#"{{"jsonrpc": "2.0", "id": {id}, "method": "tools/call", "params": {{"name": "call_tool", "arguments": {{"server_name": "{server}", "tool_name": "{tool}", "session_id": "{CALLER_REF}", "arguments": {{"x": ""#
    )
    .into_bytes();
    body.push(0xff);
    body.extend_from_slice(br#""}}}}"#);
    Probe::post(&Value::Null).raw(&body)
}

/// The start of the message Python's SDK gives a body that is not UTF-8; the rest names
/// the line and column.
const NOT_UTF8_MESSAGE: &str = "Parse error: invalid unicode code point at line 1 column ";

/// While a closed tool's door is Native, a body that is not UTF-8 is answered as Python's
/// SDK answers it, before any gate: HTTP 400 carrying the request's MCP session, with a
/// JSON-RPC parse error (-32700) and a null id. Held or unheld, whatever closed tool it
/// names, nothing is passed to the policy, dispatched or relayed.
#[tokio::test]
async fn a_body_not_utf8_is_answered_with_pythons_parse_error_and_never_relayed() {
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (index, (tool, (server, door_tool))) in (0u64..).zip(CLOSED) {
        let gateway = Gateway::with_native(&[(server, door_tool)]).await;
        let door = gateway.door(GatewayMount::Native, "key-1");
        for (held, session) in [(true, SESSION), (false, UNHELD_SESSION)] {
            let probe = not_utf8(950 + index, server, tool).set("mcp-session-id", session);
            gateway.ensure_entry(api_key_owner("key-1"));
            let answer = send(&door, &probe).await;
            let body: Value = serde_json::from_str(&answer.body).unwrap_or(Value::Null);
            let message = body["error"]["message"].as_str().unwrap_or_default();
            let header = |wanted: &str| {
                answer
                    .headers
                    .iter()
                    .find(|(name, _)| name == wanted)
                    .map(|(_, value)| value.clone())
            };
            let label = format!("{server}:{door_tool} held={held}");
            observed.push((
                label.clone(),
                answer.status,
                header("content-type"),
                header("mcp-session-id"),
                body["jsonrpc"].clone(),
                body["id"].clone(),
                body["error"]["code"].clone(),
                message.starts_with(NOT_UTF8_MESSAGE),
                take(&gateway.passes).len(),
                take(&gateway.dispatched).len(),
                take(&gateway.relayed).len(),
            ));
            wanted.push((
                label,
                400,
                Some("application/json".to_owned()),
                Some(session.to_owned()),
                json!("2.0"),
                Value::Null,
                json!(-32700),
                true,
                0,
                0,
                0,
            ));
        }
    }
    assert_eq!(observed, wanted);
}

/// `rows` numbered from `first`.
fn numbered(first: u64, rows: Vec<PendingReading>) -> Vec<(u64, Reading)> {
    (first..)
        .zip(rows)
        .map(|(id, (label, build, ping))| {
            (
                id,
                Reading {
                    label,
                    probe: build(id),
                    ping,
                },
            )
        })
        .collect()
}

/// Each closed tool, the door that makes it Native, and the server its door is on.
const CLOSED: [(&str, (&str, &str)); 3] = [
    ("set_variable", ("gobby", "set_variable")),
    ("apply_persona", ("gobby-agents", "apply_persona")),
    (
        "apply_agent_definition",
        ("gobby-agents", "apply_agent_definition"),
    ),
];

/// Sends every reading through `gateway`: per row, the label, the answer body, the policy
/// passes, the dispatches and the relays.
async fn observe(
    gateway: &Gateway,
    rows: Vec<(u64, Reading)>,
) -> Vec<(String, String, usize, usize, usize)> {
    let door = gateway.door(GatewayMount::Native, "key-1");
    let mut observed = Vec::new();
    for (_, reading) in rows {
        gateway.ping(reading.ping);
        let (body, passes, dispatched, relayed, _) = serve(gateway, &door, &reading.probe).await;
        gateway.ping(Ping::Result);
        observed.push((
            reading.label.to_owned(),
            body,
            passes.len(),
            dispatched.len(),
            relayed,
        ));
    }
    observed
}

/// A call naming a closed tool whose door is Native, failing any native condition in any
/// reading, is answered with the closed tool's refusal: nothing is passed to the policy,
/// dispatched or relayed. The server it names does not matter; the tool name decides.
#[tokio::test]
async fn a_closed_tool_failing_a_native_condition_is_refused_and_never_relayed() {
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (index, (tool, (server, door_tool))) in (0u64..).zip(CLOSED) {
        let gateway = Gateway::with_native(&[(server, door_tool)]).await;
        let rows = readings(100 * (index + 1), server, tool);
        for (id, reading) in &rows {
            wanted.push((
                format!("{server}:{door_tool} {}", reading.label),
                native(*id, &refusal(tool), true),
                0,
                0,
                0,
            ));
        }
        for (label, body, passes, dispatched, relayed) in observe(&gateway, rows).await {
            observed.push((
                format!("{server}:{door_tool} {label}"),
                body,
                passes,
                dispatched,
                relayed,
            ));
        }
    }
    assert_eq!(observed, wanted);
}

/// With no closed tool's door Native, every one of those calls relays whole, as today.
#[tokio::test]
async fn with_no_closed_door_native_the_same_calls_relay_whole() {
    let gateway = Gateway::new().await;
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (index, (tool, (server, _))) in (0u64..).zip(CLOSED) {
        let rows = readings(100 * (index + 1), server, tool);
        for (_, reading) in &rows {
            wanted.push((
                format!("{server} {}", reading.label),
                reading.probe.relayed(),
                0,
                0,
                1,
            ));
        }
        for (label, body, passes, dispatched, relayed) in observe(&gateway, rows).await {
            observed.push((
                format!("{server} {label}"),
                body,
                passes,
                dispatched,
                relayed,
            ));
        }
    }
    assert_eq!(observed, wanted);
}

/// A POST no entry holds is read while a closed tool's door is Native: a call naming that
/// tool is refused with the same body a held request gets, and is never relayed.
#[tokio::test]
async fn an_unheld_call_naming_a_closed_tool_is_refused_with_the_held_body() {
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (index, (tool, (server, door_tool))) in (0u64..).zip(CLOSED) {
        let gateway = Gateway::with_native(&[(server, door_tool)]).await;
        let door = gateway.door(GatewayMount::Native, "key-1");
        let id = 900 + index;
        let probe = Probe::post(&call_tool(
            id,
            json!({"server_name": server, "tool_name": tool, "arguments": {}}),
        ));
        let (held, ..) = serve(&gateway, &door, &probe).await;
        let unheld = probe.set("mcp-session-id", UNHELD_SESSION);
        let (body, passes, dispatched, relayed, _) = serve(&gateway, &door, &unheld).await;
        let label = format!("{server}:{door_tool}");
        observed.push((
            label.clone(),
            body.clone(),
            held == body,
            passes.len(),
            dispatched.len(),
            relayed,
        ));
        wanted.push((label, native(id, &refusal(tool), true), true, 0, 0, 0));
    }
    assert_eq!(observed, wanted);
}

/// Python's `/mcp` `call_tool` takes no `args` parameter and its SDK drops the unknown
/// key, so a route only `args` carries names no tool there. Native door or not, held or
/// unheld, such a call relays whole: nothing is passed to the policy or dispatched.
#[tokio::test]
async fn a_route_only_the_args_alias_carries_relays_whole() {
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for native_door in [false, true] {
        for (index, (tool, (server, door_tool))) in (0u64..).zip(CLOSED) {
            let gateway = if native_door {
                Gateway::with_native(&[(server, door_tool)]).await
            } else {
                Gateway::new().await
            };
            let door = gateway.door(GatewayMount::Native, "key-1");
            for (id, (label, build, _)) in (700 + 10 * index..).zip(alias_rows(server, tool)) {
                for held in [true, false] {
                    let probe = if held {
                        build(id)
                    } else {
                        build(id).set("mcp-session-id", UNHELD_SESSION)
                    };
                    let (body, passes, dispatched, relayed, _) =
                        serve(&gateway, &door, &probe).await;
                    let label =
                        format!("native={native_door} {server}:{door_tool} held={held} {label}");
                    observed.push((label.clone(), body, passes.len(), dispatched.len(), relayed));
                    wanted.push((label, probe.relayed(), 0, 0, 1));
                }
            }
        }
    }
    assert_eq!(observed, wanted);
}

/// With no closed tool's door Native, an unheld POST relays whole, as today.
#[tokio::test]
async fn with_no_closed_door_native_an_unheld_call_relays_whole() {
    let gateway = Gateway::new().await;
    let door = gateway.door(GatewayMount::Native, "key-1");
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for (index, (tool, (server, _))) in (0u64..).zip(CLOSED) {
        let probe = Probe::post(&call_tool(
            900 + index,
            json!({"server_name": server, "tool_name": tool, "session_id": CALLER_REF, "arguments": {}}),
        ))
        .set("mcp-session-id", UNHELD_SESSION);
        let (body, passes, dispatched, relayed, _) = serve(&gateway, &door, &probe).await;
        observed.push((server, body, passes.len(), dispatched.len(), relayed));
        wanted.push((server, probe.relayed(), 0, 0, 1));
    }
    assert_eq!(observed, wanted);
}

// The gate.

fn policy() -> Arc<dyn PreDispatch> {
    Arc::new(FixturePolicy {
        decide: Mutex::new(Decide::Allow),
        passes: Arc::default(),
    })
}

/// A backend table with every MCP door Native when in `native`, Compare when in `compare`,
/// and Proxy otherwise.
fn door_table(native: &[Door], compare: &[Door]) -> BackendTable {
    let entries = Door::ALL.into_iter().filter_map(|door| {
        let (server, tool) = door.tool()?;
        let backend = if native.contains(&door) {
            Backend::Native
        } else if compare.contains(&door) {
            Backend::Compare
        } else {
            Backend::Proxy
        };
        Some((ToolKey::new(server, tool), backend))
    });
    BackendTable::new(entries, Some(policy())).expect("a table with a bound policy")
}

const WIRED: Wiring = Wiring {
    sessions: true,
    cancel: true,
};

/// The doors the sessions family serves, switched together.
const SESSIONS_DOORS: [Door; 2] = [Door::HttpSetVariable, Door::DirtyPathApprovals];

fn every_door_but(native: &[Door]) -> Vec<Door> {
    Door::ALL
        .into_iter()
        .filter(|door| !native.contains(door))
        .collect()
}

/// With only one switch Native (the sessions family, or one MCP door), the gate refuses
/// and names every other door.
#[test]
fn the_gate_refuses_and_names_every_door_that_is_not_native() {
    let mut switches: Vec<Vec<Door>> = vec![SESSIONS_DOORS.to_vec()];
    switches.extend(
        Door::ALL
            .into_iter()
            .filter(|door| door.tool().is_some())
            .map(|door| vec![door]),
    );
    let observed: Vec<_> = switches
        .iter()
        .map(|native| {
            let sessions = if native.contains(&Door::HttpSetVariable) {
                RouteBackend::Native
            } else {
                RouteBackend::Proxy
            };
            (
                native.clone(),
                admits(sessions, Some(&door_table(native, &[])), WIRED),
            )
        })
        .collect();
    let wanted: Vec<_> = switches
        .iter()
        .map(|native| {
            (
                native.clone(),
                Err(DoorRefusal::NotNative(every_door_but(native))),
            )
        })
        .collect();
    assert_eq!(observed, wanted);
}

/// Every door Native with every part bound is admitted.
#[test]
fn the_gate_admits_when_every_door_is_native_and_wired() {
    assert_eq!(
        admits(
            RouteBackend::Native,
            Some(&door_table(&Door::ALL, &[])),
            WIRED
        ),
        Ok(())
    );
}

/// A door on Compare is not Native: the sessions family on Compare refuses both HTTP
/// doors, and an MCP door on Compare refuses that door.
#[test]
fn a_door_on_compare_is_not_native() {
    let mcp_doors: Vec<Door> = every_door_but(&SESSIONS_DOORS);
    let observed = [
        admits(
            RouteBackend::Compare,
            Some(&door_table(&Door::ALL, &[])),
            WIRED,
        ),
        admits(
            RouteBackend::Native,
            Some(&door_table(
                &every_door_but(&[Door::GobbySetVariable]),
                &[Door::GobbySetVariable],
            )),
            WIRED,
        ),
        admits(
            RouteBackend::Native,
            Some(&door_table(&SESSIONS_DOORS, &mcp_doors)),
            WIRED,
        ),
    ];
    let wanted = [
        Err(DoorRefusal::NotNative(SESSIONS_DOORS.to_vec())),
        Err(DoorRefusal::NotNative(vec![Door::GobbySetVariable])),
        Err(DoorRefusal::NotNative(mcp_doors)),
    ];
    assert_eq!(observed, wanted);
}

/// A Native door while the native tools, the session table or the cancel registry is
/// unbound is Unwired; with no door Native the refusal names every door.
#[test]
fn a_native_door_with_an_unbound_part_is_unwired() {
    let all_native = door_table(&Door::ALL, &[]);
    let observed = [
        admits(
            RouteBackend::Native,
            Some(&all_native),
            Wiring {
                sessions: false,
                cancel: true,
            },
        ),
        admits(
            RouteBackend::Native,
            Some(&all_native),
            Wiring {
                sessions: true,
                cancel: false,
            },
        ),
        admits(RouteBackend::Native, None, WIRED),
        admits(
            RouteBackend::Proxy,
            Some(&door_table(&[Door::ApplyPersona], &[])),
            Wiring {
                sessions: false,
                cancel: false,
            },
        ),
        admits(
            RouteBackend::Proxy,
            None,
            Wiring {
                sessions: false,
                cancel: false,
            },
        ),
    ];
    let wanted = [
        Err(DoorRefusal::Unwired),
        Err(DoorRefusal::Unwired),
        Err(DoorRefusal::Unwired),
        Err(DoorRefusal::Unwired),
        Err(DoorRefusal::NotNative(Door::ALL.to_vec())),
    ];
    assert_eq!(observed, wanted);
}

/// The two HTTP doors are served by one family switch: the sessions family's backend
/// makes both native or neither, so the gate's one sessions input covers both.
#[tokio::test]
async fn the_sessions_family_serves_both_http_doors_together() {
    let gateway = Gateway::new().await;
    let state = FrontDoorState::new(
        gateway.backend,
        BackendState::Down,
        auth(Arc::new(FixedKey("key-1"))),
    );
    let mut observed = Vec::new();
    let mut wanted = Vec::new();
    for backend in [
        RouteBackend::Native,
        RouteBackend::Proxy,
        RouteBackend::Compare,
    ] {
        let routes = BTreeMap::from([("sessions".to_owned(), backend)]);
        let table = RouteTable::new(FAMILIES, &routes, &state);
        for path in HTTP_DOORS {
            observed.push((
                backend,
                path,
                table.native_path(&state, &Method::POST, path, false),
            ));
            wanted.push((backend, path, backend == RouteBackend::Native));
        }
    }
    assert_eq!(observed, wanted);
}

/// The doors that exist, in [`Door::ALL`] order: the sessions family's two HTTP doors and
/// the four MCP tools the live registry serves. `gobby-workflows` serves no `set_variable`
/// (Python registers none), so no door waits on it.
const SIX_DOORS: [Door; 6] = [
    Door::HttpSetVariable,
    Door::GobbySetVariable,
    Door::ApplyPersona,
    Door::ApplyAgentDefinition,
    Door::HoldSessionClaims,
    Door::DirtyPathApprovals,
];

/// The gate waits on the six doors alone: with those Native and every part bound it admits.
#[test]
fn the_gate_admits_with_the_six_doors_native_and_wired() {
    assert_eq!(Door::ALL.to_vec(), SIX_DOORS.to_vec());
    assert_eq!(
        admits(
            RouteBackend::Native,
            Some(&door_table(&SIX_DOORS, &[])),
            WIRED
        ),
        Ok(())
    );
}

/// Every MCP door names a tool the live registry registers, and `gobby-workflows`
/// registers no `set_variable`: with every door Native the gate admits, and with one door
/// left on Proxy it refuses and names that door alone.
#[tokio::test]
async fn every_door_is_registered_and_the_live_registry_admits() -> anyhow::Result<()> {
    let fixture = crate::rule2_support::Fixture::open().await?;
    let mcp_doors: Vec<Door> = Door::ALL
        .into_iter()
        .filter(|door| door.tool().is_some())
        .collect();
    let registered: Vec<(Door, bool)> = mcp_doors
        .iter()
        .filter_map(|&door| {
            let (server, tool) = door.tool()?;
            Some((door, fixture.registry.tool(server, tool).is_some()))
        })
        .collect();
    let wanted: Vec<(Door, bool)> = mcp_doors.iter().map(|&door| (door, true)).collect();
    assert_eq!(registered, wanted);
    assert!(
        fixture
            .registry
            .tool("gobby-workflows", "set_variable")
            .is_none()
    );
    let table = |native: &[Door]| {
        let keys: Vec<ToolKey> = native
            .iter()
            .filter_map(|door| door.tool())
            .map(|(server, tool)| ToolKey::new(server, tool))
            .collect();
        gobby_daemon::serve::backend_table(&fixture.registry, &keys, Some(policy()))
    };
    let all_but_hold: Vec<Door> = mcp_doors
        .iter()
        .copied()
        .filter(|&door| door != Door::HoldSessionClaims)
        .collect();
    let observed = [
        admits(RouteBackend::Native, Some(&table(&mcp_doors)?), WIRED),
        admits(RouteBackend::Native, Some(&table(&all_but_hold)?), WIRED),
    ];
    let wanted = [
        Ok(()),
        Err(DoorRefusal::NotNative(vec![Door::HoldSessionClaims])),
    ];
    assert_eq!(observed, wanted);
    Ok(())
}

/// With the gate admitted (every door Native), a call naming `gobby-workflows:set_variable`,
/// direct or through the call_tool wrapper, gets the closed `set_variable` refusal: the
/// tool is closed by its name alone, so nothing is dispatched and nothing is relayed. With
/// no door Native the same calls relay whole, and Python answers its unknown tool.
#[tokio::test]
async fn a_workflows_set_variable_call_is_refused_while_the_gate_admits() {
    let rows = || {
        let mut rows = readings(1_100, "gobby-workflows", "set_variable");
        let probe = Probe::post(&call_tool(
            1_099,
            json!({
                "server_name": "gobby-workflows",
                "tool_name": "set_variable",
                "session_id": CALLER_REF,
                "arguments": {"name": "fixture_flag", "value": 1},
            }),
        ));
        rows.push((
            1_099,
            Reading {
                label: "call_tool wrapper, well formed",
                probe,
                ping: Ping::Result,
            },
        ));
        rows
    };
    let native: Vec<(&str, &str)> = Door::ALL.into_iter().filter_map(Door::tool).collect();
    let admitted = Gateway::with_native(&native).await;
    let shut = Gateway::new().await;
    let mut wanted = Vec::new();
    for (id, reading) in rows() {
        wanted.push((
            format!("admitted {}", reading.label),
            native_answer(id),
            0,
            0,
            0,
        ));
    }
    for (_, reading) in rows() {
        wanted.push((
            format!("shut {}", reading.label),
            reading.probe.relayed(),
            0,
            0,
            1,
        ));
    }
    let mut observed = Vec::new();
    for (mode, gateway) in [("admitted", &admitted), ("shut", &shut)] {
        for (label, body, passes, dispatched, relayed) in observe(gateway, rows()).await {
            observed.push((format!("{mode} {label}"), body, passes, dispatched, relayed));
        }
    }
    assert_eq!(observed, wanted);
}

/// The closed `set_variable` refusal for request `id`.
fn native_answer(id: u64) -> String {
    native(id, &refusal("set_variable"), true)
}
