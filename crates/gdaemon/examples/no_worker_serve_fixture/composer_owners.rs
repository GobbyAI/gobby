//! Reports what the composer ledger's consumers find in a real start's own context.

use std::sync::{Arc, RwLock};

use gobby_core::family::FamilyContext;
use gobby_daemon::{codex_window_code::WindowLinker, hook_handoff_delivery};
use gobby_terminals::{
    family::{RouteLatch, SupervisorMode},
    write_api::Route,
};
use serde_json::json;

/// Runs inside the start, before its terminal host does. The report is complete once it exists.
pub(super) fn observe(context: FamilyContext) {
    let latch = context.extension::<RouteLatch>();
    let report = json!({
        "latch": latch.as_deref().map(|latch| match latch.mode() {
            SupervisorMode::Owner => "owner",
            SupervisorMode::Observer => "observer",
        }),
        "linker_settles": context
            .extension::<Arc<WindowLinker>>()
            .map(|linker| linker.settles_submits()),
        // The hook processor binds its handoff owner from these two.
        "handoff_owner": latch
            .as_deref()
            .and_then(hook_handoff_delivery::Owner::bind)
            .is_some(),
        "terminal_route_slot": context.extension::<RwLock<Option<Arc<Route>>>>().is_some(),
    });
    let written = std::fs::write("composer-owners.tmp", report.to_string())
        .and_then(|()| std::fs::rename("composer-owners.tmp", "composer-owners"));
    if let Err(error) = written {
        eprintln!("composer owners report: {error}");
    }
}
