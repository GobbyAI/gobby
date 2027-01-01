//! The `worktree_delete_recovery` slot has one native step and one owner row, and the row
//! takes the slot only with the native `delete_worktree` tool.

use std::sync::Arc;
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::ToolRegistry;
use gobby_core::recovery_step::{RecoveryRegistry, RecoverySlot, StepTiming};
use gobby_core::route_family::BoxFut;

use super::{FAMILY, register};
use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey};
use crate::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};
use crate::mcp::intercept::{CallerSessions, NativeTools};
use crate::mcp::routing::{Backend, BackendTable, ToolKey};

struct Unused;

impl PreDispatch for Unused {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        panic!("ownership ran the policy pass")
    }
}

impl CallerSessions for Unused {
    fn resolve<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        panic!("ownership resolved a caller session")
    }
}

/// A serve whose checkout tools are all proxied, except `native`.
fn serve(native: &[(&str, &str)]) -> FamilyContext {
    let registry = ToolRegistry::new(gobby_agents::checkout_tools::families(
        FamilyContext::unconfigured(),
    ))
    .expect("checkout tools");
    let entries: Vec<_> = BackendTable::compiled_default(&registry)
        .entries()
        .map(|(key, backend)| (key.clone(), backend))
        .chain(
            native
                .iter()
                .map(|(server, tool)| (ToolKey::new(*server, *tool), Backend::Native)),
        )
        .collect();
    let table = BackendTable::new(entries, Some(Arc::new(Unused))).expect("backend table");
    let mut extensions = Extensions::new();
    extensions.insert(NativeTools::new(registry, table, Arc::new(Unused)));
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: "/nonexistent/synthetic-gobby-home".into(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

#[test]
fn the_slot_follows_the_native_delete_tool() {
    let registry = RecoveryRegistry::default();
    register(&registry).expect("the slot is free");
    let steps = registry.freeze();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].family, FAMILY);
    assert_eq!(steps[0].slot, RecoverySlot::WorktreeDeleteRecovery);
    assert_eq!(steps[0].timing, StepTiming::OncePerProcess);

    let key = OwnerKey::Recovery(RecoverySlot::WorktreeDeleteRecovery);
    let rows: Vec<_> = OWNER_TABLE
        .iter()
        .filter(|row| row.keys.contains(&key))
        .collect();
    assert_eq!(rows.len(), 1, "one owner row");
    assert_eq!(rows[0].family, FAMILY);
    let cut = rows[0].cut;
    assert!(!cut(&FamilyContext::unconfigured()));
    assert!(!cut(&serve(&[])));
    assert!(!cut(&serve(&[
        ("gobby-worktrees", "get_worktree"),
        ("gobby-clones", "delete_clone"),
    ])));
    assert!(cut(&serve(&[("gobby-worktrees", "delete_worktree")])));
}
