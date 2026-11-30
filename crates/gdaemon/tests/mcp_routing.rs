//! The gateway's per-tool backend table over a composed registry of synthetic
//! fixture families: every server:tool resolves to its compiled backend, a tool
//! with no entry resolves to Proxy, a Compare entry dispatches as Proxy, and a
//! Native entry without a bound PreDispatch is refused.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::routing::{Backend, BackendTable, Dispatch, RoutingError, ToolKey};
use serde_json::Value;

const SHARED_SERVER: &str = "fixture-gw";
const SHARED_DESCRIPTION: &str = "Fixture gateway server";
const SIDE_SERVER: &str = "fixture-side";

/// A policy that allows every call. No test here runs the policy pass.
struct FixturePolicy;

impl PreDispatch for FixturePolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

fn fixture_tool(name: &'static str) -> ToolDefinition {
    ToolDefinition::new(name, "Fixture tool", |_ctx, _request: Value| async {
        Ok::<Value, ToolError>(Value::Null)
    })
}

struct FirstFamily;

impl ToolFamily for FirstFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            SHARED_SERVER,
            SHARED_DESCRIPTION,
            vec![fixture_tool("first_native"), fixture_tool("first_proxy")],
        )
    }
}

struct SecondFamily;

impl ToolFamily for SecondFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            SHARED_SERVER,
            SHARED_DESCRIPTION,
            vec![fixture_tool("second_compare")],
        )
    }
}

struct SideFamily;

impl ToolFamily for SideFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            SIDE_SERVER,
            "Fixture side server",
            vec![fixture_tool("side_native")],
        )
    }
}

/// Two families composed into one server, plus a second server.
fn fixture_registry() -> ToolRegistry {
    ToolRegistry::new(vec![
        Box::new(FirstFamily),
        Box::new(SecondFamily),
        Box::new(SideFamily),
    ])
    .expect("the fixture families compose")
}

/// Every server:tool the registry composes, in discovery order.
fn registered_keys(registry: &ToolRegistry) -> Vec<ToolKey> {
    registry
        .servers()
        .flat_map(|(server, _)| {
            registry
                .tools(server)
                .map(move |tool| ToolKey::new(server, tool.name()))
        })
        .collect()
}

/// The fixture's compiled backend for each registered tool, by tool name.
fn fixture_backend(tool: &str) -> Backend {
    match tool {
        "first_native" | "side_native" => Backend::Native,
        "second_compare" => Backend::Compare,
        _ => Backend::Proxy,
    }
}

fn fixture_entries(registry: &ToolRegistry) -> Vec<(ToolKey, Backend)> {
    registered_keys(registry)
        .into_iter()
        .map(|key| {
            let backend = fixture_backend(&key.tool);
            (key, backend)
        })
        .collect()
}

/// A dispatch decision in a comparable form: Native records whether it carries
/// exactly `policy`.
#[derive(Debug, PartialEq, Eq)]
enum Routed {
    Native { bound_policy: bool },
    Proxy,
}

fn routed(dispatch: Dispatch, policy: &Arc<dyn PreDispatch>) -> Routed {
    match dispatch {
        Dispatch::Native(bound) => Routed::Native {
            bound_policy: Arc::ptr_eq(&bound, policy),
        },
        Dispatch::Proxy => Routed::Proxy,
    }
}

fn fixture_policy() -> Arc<dyn PreDispatch> {
    Arc::new(FixturePolicy)
}

#[test]
fn every_registered_tool_resolves_to_its_compiled_backend() {
    let registry = fixture_registry();
    let policy = fixture_policy();
    let table = BackendTable::new(fixture_entries(&registry), Some(Arc::clone(&policy)))
        .expect("a Native entry with a bound policy builds");

    let resolved: Vec<(String, String, Backend, Routed)> = registered_keys(&registry)
        .into_iter()
        .map(|key| {
            let backend = table.backend(&key.server, &key.tool);
            let dispatch = routed(table.dispatch(&key.server, &key.tool), &policy);
            (key.server, key.tool, backend, dispatch)
        })
        .collect();

    assert_eq!(
        resolved,
        vec![
            (
                SHARED_SERVER.to_owned(),
                "first_native".to_owned(),
                Backend::Native,
                Routed::Native { bound_policy: true },
            ),
            (
                SHARED_SERVER.to_owned(),
                "first_proxy".to_owned(),
                Backend::Proxy,
                Routed::Proxy,
            ),
            (
                SHARED_SERVER.to_owned(),
                "second_compare".to_owned(),
                Backend::Compare,
                Routed::Proxy,
            ),
            (
                SIDE_SERVER.to_owned(),
                "side_native".to_owned(),
                Backend::Native,
                Routed::Native { bound_policy: true },
            ),
        ],
    );
}

#[test]
fn compiled_default_puts_every_registered_tool_on_proxy() {
    let registry = fixture_registry();
    let table = BackendTable::compiled_default(&registry);

    let entries: Vec<(ToolKey, Backend)> = table
        .entries()
        .map(|(key, backend)| (key.clone(), backend))
        .collect();
    let every_tool_on_proxy: Vec<(ToolKey, Backend)> = registered_keys(&registry)
        .into_iter()
        .map(|key| (key, Backend::Proxy))
        .collect();

    assert_eq!(entries.len(), 4, "entries: {entries:?}");
    assert_eq!(entries, every_tool_on_proxy);
}

#[test]
fn an_unknown_tool_resolves_to_proxy() {
    let registry = fixture_registry();
    let policy = fixture_policy();
    let table = BackendTable::new(fixture_entries(&registry), Some(Arc::clone(&policy)))
        .expect("a Native entry with a bound policy builds");

    let lookups = [
        (SHARED_SERVER, "first_native"),
        (SHARED_SERVER, "unregistered_tool"),
        ("fixture-unregistered", "first_native"),
    ];
    let resolved: Vec<(Backend, Routed)> = lookups
        .iter()
        .map(|(server, tool)| {
            (
                table.backend(server, tool),
                routed(table.dispatch(server, tool), &policy),
            )
        })
        .collect();

    assert_eq!(
        resolved,
        vec![
            (Backend::Native, Routed::Native { bound_policy: true }),
            (Backend::Proxy, Routed::Proxy),
            (Backend::Proxy, Routed::Proxy),
        ],
        "a Native sibling on the same server stays Native while an unknown tool or server is Proxy",
    );
}

#[test]
fn a_compare_entry_dispatches_as_proxy() {
    let policy = fixture_policy();
    let table = BackendTable::new(
        [
            (ToolKey::new(SHARED_SERVER, "first_native"), Backend::Native),
            (
                ToolKey::new(SHARED_SERVER, "second_compare"),
                Backend::Compare,
            ),
        ],
        Some(Arc::clone(&policy)),
    )
    .expect("a Native entry with a bound policy builds");

    let compare = (
        table.backend(SHARED_SERVER, "second_compare"),
        routed(table.dispatch(SHARED_SERVER, "second_compare"), &policy),
    );

    assert_eq!(
        compare,
        (Backend::Compare, Routed::Proxy),
        "the entry stays Compare and dispatches as Proxy even with a policy bound",
    );
}

#[test]
fn a_native_entry_without_a_bound_predispatch_is_refused() {
    let only_native = BackendTable::new(
        [(ToolKey::new(SIDE_SERVER, "side_native"), Backend::Native)],
        None,
    );
    let native_among_others = BackendTable::new(
        [
            (ToolKey::new(SHARED_SERVER, "first_proxy"), Backend::Proxy),
            (
                ToolKey::new(SHARED_SERVER, "second_compare"),
                Backend::Compare,
            ),
            (ToolKey::new(SHARED_SERVER, "first_native"), Backend::Native),
        ],
        None,
    );

    assert_eq!(
        (only_native.err(), native_among_others.err()),
        (
            Some(RoutingError::NativeWithoutPolicy {
                server: SIDE_SERVER.to_owned(),
                tool: "side_native".to_owned(),
            }),
            Some(RoutingError::NativeWithoutPolicy {
                server: SHARED_SERVER.to_owned(),
                tool: "first_native".to_owned(),
            }),
        ),
    );
}

#[test]
fn a_table_without_native_entries_builds_without_a_policy() {
    let table = BackendTable::new(
        [
            (ToolKey::new(SHARED_SERVER, "first_proxy"), Backend::Proxy),
            (
                ToolKey::new(SHARED_SERVER, "second_compare"),
                Backend::Compare,
            ),
        ],
        None,
    )
    .expect("Proxy and Compare entries need no policy");

    let backends = (
        table.backend(SHARED_SERVER, "first_proxy"),
        table.backend(SHARED_SERVER, "second_compare"),
        matches!(
            table.dispatch(SHARED_SERVER, "second_compare"),
            Dispatch::Proxy
        ),
    );

    assert_eq!(backends, (Backend::Proxy, Backend::Compare, true));
}
