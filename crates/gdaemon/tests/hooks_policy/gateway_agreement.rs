//! HOOK-3 C2: hook ingress and the gateway's rule pass follow one backend. The gateway takes
//! the hook door's rule pass exactly when the hooks family resolves Native, through the same
//! activation plan the front door uses, so no routes value or compiled default runs them apart
//! (map-v2 A9-D37: no start refusal is built, because they cannot split).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::Extensions;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::gateway_slot::{GatewaySlot, gateway};
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PolicyStamp, PreDispatch,
};
use gobby_ingress::family::HOOKS_FAMILY;
use serde_json::{Map, json};

/// A policy that answers one fixed deny and counts its calls.
struct Probe {
    calls: AtomicUsize,
}

const PROBE_DEADLINE: Duration = Duration::from_secs(7);

impl Probe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
        })
    }
}

impl PreDispatch for Probe {
    fn deadline(&self) -> Duration {
        PROBE_DEADLINE
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(PolicyOutcome::Deny(json!({"probe": true}))) })
    }

    fn admits_effect(&self, _stamp: &PolicyStamp) -> bool {
        true
    }
}

fn routes(hooks: Option<RouteBackend>) -> BTreeMap<String, RouteBackend> {
    hooks
        .map(|backend| BTreeMap::from([(HOOKS_FAMILY.to_owned(), backend)]))
        .unwrap_or_default()
}

/// The hooks family's backend as the front door's activation plan resolves `routes`.
fn resolved(routes: &BTreeMap<String, RouteBackend>) -> Result<RouteBackend> {
    activation_plan(FAMILIES, routes)
        .into_iter()
        .find(|entry| entry.family.name() == HOOKS_FAMILY)
        .map(|entry| entry.backend)
        .context("the hooks family is registered")
}

fn call() -> CanonicalCall {
    CanonicalCall {
        server: "fixture-server".to_owned(),
        tool: "fixture-tool".to_owned(),
        arguments: Map::new(),
    }
}

fn stamp() -> PolicyStamp {
    PolicyStamp {
        generation: 1,
        ticket: None,
        unresolved: None,
    }
}

/// For the compiled default and each routes value, the gateway keeps the preflight unless the
/// hooks family resolves Native, and then answers through the hook door's slot. `None` passes
/// through unchanged off Native.
#[test]
fn the_gateway_policy_follows_the_hooks_backend() -> Result<()> {
    for hooks in [
        None,
        Some(RouteBackend::Native),
        Some(RouteBackend::Proxy),
        Some(RouteBackend::Compare),
    ] {
        let routes = routes(hooks);
        let native = resolved(&routes)? == RouteBackend::Native;
        let preflight: Arc<dyn PreDispatch> = Probe::new();
        let mut extensions = Extensions::new();
        let chosen = gateway(&routes, Some(Arc::clone(&preflight)), &mut extensions)
            .context("a preflight was given")?;
        let slot = extensions.get::<GatewaySlot>();
        if native {
            ensure!(
                !Arc::ptr_eq(&chosen, &preflight),
                "hooks {hooks:?} resolves Native, so the gateway leaves the preflight"
            );
            ensure!(
                slot.is_some(),
                "hooks {hooks:?}: the door's slot is published"
            );
        } else {
            ensure!(
                Arc::ptr_eq(&chosen, &preflight),
                "hooks {hooks:?} is not Native, so the gateway keeps the preflight"
            );
            ensure!(slot.is_none(), "hooks {hooks:?}: no slot is published");
            let mut extensions = Extensions::new();
            ensure!(
                gateway(&routes, None, &mut extensions).is_none(),
                "hooks {hooks:?}: an absent preflight stays absent"
            );
        }
    }
    Ok(())
}

/// Until the hook door fills its slot the Native gateway refuses as unavailable and admits no
/// effect; it never allows. Once filled it answers through the door's policy.
#[test]
fn the_native_gateway_fails_closed_until_the_door_binds() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut extensions = Extensions::new();
    let chosen = gateway(
        &routes(Some(RouteBackend::Native)),
        Some(Probe::new()),
        &mut extensions,
    )
    .context("the Native gateway answers")?;
    let ctx = CallContext::new("00000000-0000-4000-8000-000000000001", None);
    let call = call();

    let unbound = runtime.block_on(chosen.before(&ctx, &call));
    ensure!(
        matches!(unbound, Err(PolicyError::Unavailable)),
        "an unbound gateway refuses as unavailable, got {unbound:?}"
    );
    ensure!(
        !chosen.admits_effect(&stamp()),
        "an unbound gateway admits no effect"
    );

    let door = Probe::new();
    extensions
        .get::<GatewaySlot>()
        .context("the door's slot is published")?
        .fill(Arc::clone(&door) as Arc<dyn PreDispatch>);
    let bound = runtime.block_on(chosen.before(&ctx, &call));
    ensure!(
        matches!(&bound, Ok(PolicyOutcome::Deny(body)) if body == &json!({"probe": true})),
        "a bound gateway answers through the door's policy, got {bound:?}"
    );
    ensure!(
        door.calls.load(Ordering::SeqCst) == 1,
        "the door's policy ran once"
    );
    ensure!(
        chosen.admits_effect(&stamp()),
        "a bound gateway asks the door's policy"
    );
    ensure!(
        chosen.deadline() == PROBE_DEADLINE,
        "a bound gateway waits as long as the door's policy"
    );
    Ok(())
}

/// Serve's gateway call reaches this decision: the hook door's `gateway` hands its arguments to
/// it unchanged.
#[test]
fn the_hook_doors_gateway_is_this_decision() -> Result<()> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/serve/hook_door.rs");
    let door: String = std::fs::read_to_string(path)?
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let body = door
        .split("pubfngateway(")
        .nth(1)
        .context("hook_door.rs declares gateway")?;
    let body = &body[body.find('{').context("gateway has a body")?..];
    let body = &body[..=body.find('}').context("gateway's body closes")?];
    ensure!(
        body == "{gateway_slot::gateway(routes,preflight,extensions)}",
        "the hook door's gateway delegates to gateway_slot::gateway, found {body}"
    );
    Ok(())
}
