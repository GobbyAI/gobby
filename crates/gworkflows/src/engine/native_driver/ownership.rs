//! The host half of the before-tool ownership facts (hooks.py:586-620), lent from the reads the
//! caller built for one delivery after its checkout row admitted the path. The driver keeps no
//! reader of its own.

use std::path::Path;

use serde_json::Value;

use super::{DeliveryNode, OwnershipHost};
use crate::engine::FactReads;
use crate::engine::driver::DeliveryOwnership;
use crate::event::HookEvent;
use crate::normalize::pyre::py_strip;
use crate::seams::CheckoutReads;

/// One delivery's ownership reads, its admitted checkout and the prepared event whose tool
/// directory the facts read.
pub(super) struct LentOwnership<'a> {
    reads: &'a dyn FactReads,
    project_path: String,
    event: &'a HookEvent,
}

impl<'a> LentOwnership<'a> {
    pub(super) fn new(given: DeliveryOwnership<'a>, event: &'a HookEvent) -> Self {
        Self {
            reads: given.reads,
            project_path: given.project_path,
            event,
        }
    }

    /// The lent reads and the admitted project path, None when empty, with no checkout path
    /// resolved.
    pub(super) fn reads(&self) -> (&dyn FactReads, Option<&str>) {
        let path = Some(self.project_path.as_str()).filter(|path| !path.is_empty());
        (self.reads, path)
    }

    /// The host, with the tool directory resolved now: only when the facts ask for it, past
    /// their event, session and project gates, and only for a nonempty project path
    /// (hooks.py:585-617).
    pub(super) fn host(&self, checkout: &mut CheckoutReads<'_, DeliveryNode>) -> OwnershipHost<'_> {
        let tool_cwd = if self.project_path.is_empty() {
            None
        } else {
            effective_tool_cwd(checkout, self.event)
        };
        OwnershipHost {
            reads: self.reads,
            project_path: Some(self.project_path.clone()),
            tool_cwd,
        }
    }
}

/// `effective_tool_cwd(event.cwd, data)` (task_claim_state.py:25-42): the tool input's
/// `workdir` or `cwd`, joined onto an absolute event cwd when relative, else that event cwd,
/// each resolved on the admitted machine. A relative path with no absolute base gives none, and
/// so does a path that does not resolve or is not UTF-8, where Python would raise.
fn effective_tool_cwd(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event: &HookEvent,
) -> Option<String> {
    let mut resolve = |path: &str, base: Option<&Path>| {
        checkout
            .resolve_tool_path(path, base)
            .ok()
            .flatten()
            .and_then(|path| path.into_os_string().into_string().ok())
    };
    let base = event
        .cwd
        .as_deref()
        .filter(|cwd| !py_strip(cwd).is_empty())
        .and_then(|cwd| resolve(cwd, None));
    if let Some(Value::Object(input)) = event.data.get("tool_input") {
        for key in ["workdir", "cwd"] {
            match input.get(key) {
                Some(Value::String(path)) if !py_strip(path).is_empty() => {
                    return resolve(path, base.as_deref().map(Path::new));
                }
                _ => {}
            }
        }
    }
    base
}
