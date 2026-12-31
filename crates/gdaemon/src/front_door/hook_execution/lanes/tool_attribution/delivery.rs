//! The before-tool and after-tool handlers of one delivery, over owners built for that delivery
//! alone: every owner takes its session, machine, project and deadline from the door's
//! admission, never from the payload.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_ingress::handlers::skill_interceptor::{ROUTER, load_catalog};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_templates::bundled_skill_files;
use gobby_workflows::{
    engine::eval_context::RuleConfig,
    event::{HookEvent, HookEventType, HookResponse},
};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::super::{AttributionBundle, LaneToolServices, Lanes};
use crate::front_door::hook_execution::node_checkout::NodeCheckout;
use crate::front_door::hook_runtime::git_operation_ownership::{
    GitOperationOwnership, GitOperationScope, HubGitOperationHost,
};
use crate::hook_edit_owners::{
    HookEditOwner, IndexNotification, is_named_edit, structured_claim_wait,
};
use crate::hook_fact_reads::HookFactReads;
use crate::hook_handlers::after_tool::after_tool;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::composer::tool_ports::NativeTools;
use crate::hook_handlers::tool::{BeforeToolAdmission, ShellCwdProof, before_tool};

#[cfg(test)]
mod tests;

/// Python's result for a catalog that cannot be loaded: a call behind the router goes through
/// as a native call. The text names no path and quotes no content.
const CATALOG_UNAVAILABLE: &str = "Capability catalog unavailable; routed skill calls pass through";

/// A node's writes go unrecorded until a node checkout backend is bound.
const NODE_WRITES_UNATTRIBUTED: &str =
    "Tool writes on a node are not attributed: no node checkout backend is bound";

/// What the door admitted for one tool delivery.
#[derive(Clone, Copy)]
pub(in crate::front_door::hook_execution::lanes) struct ToolDelivery<'a> {
    pub edit_trigger: Option<&'a Arc<EditTrigger>>,
    /// The admitted row's binding; `None` when the door bound no session.
    pub binding: Option<WakeBinding<'a>>,
    /// The door-resolved project.
    pub project: Uuid,
    pub scope: EpochScope,
    pub deadline: Instant,
}

impl ToolDelivery<'_> {
    /// The machine the hook ran on: the hub for a local delivery, the node for a remote one.
    fn machine(&self, hub: Uuid) -> Uuid {
        match self.scope {
            EpochScope::Local => hub,
            EpochScope::Remote(node) => node,
        }
    }

    fn session(&self) -> Uuid {
        self.binding.map_or(Uuid::nil(), |binding| binding.session)
    }
}

impl Lanes {
    /// Runs the before-tool or after-tool handler of one delivery.
    pub(in crate::front_door::hook_execution::lanes) async fn tool_hook(
        &self,
        delivery: ToolDelivery<'_>,
        event: &mut HookEvent,
    ) -> Result<HookResponse, HandlerError> {
        // A tool decision's waits all end at its cutoff, so its refusal still reaches the client.
        let delivery = match FenceCapture::cutoff() {
            Some(cutoff) => ToolDelivery {
                deadline: delivery.deadline.min(cutoff.into_std()),
                ..delivery
            },
            None => delivery,
        };
        let handles = self.handles();
        let pool = &handles.pool;
        let machine = delivery.machine(handles.hub);
        let AttributionBundle {
            services,
            receipts,
            skills,
        } = self.tool_attribution(HookMutationScope {
            machine_id: machine,
            project_id: delivery.project,
        });
        let notify = delivery.edit_trigger.map(super::index_notifier);
        let (cutoff, claim_wait) = {
            let config = handles.config.borrow();
            let cutoff = if event.event_type == HookEventType::AfterTool {
                settlement_cutoff(delivery.deadline, &config.active_values)
            } else {
                delivery.deadline
            };
            (cutoff, structured_claim_wait(&config.active_values))
        };
        let checkout = NodeCheckout::current();
        checkout.require_project(delivery.project);
        let edits = HookEditOwner::new(
            Arc::clone(pool),
            move || checkout.clone(),
            notify
                .as_ref()
                .map(|callback| callback as IndexNotification<'_>),
        )
        .with_structured_limits(cutoff, claim_wait);
        let services = LaneToolServices {
            pool,
            execution_machine: machine,
            attribution: services,
        };
        let reads = fact_reads(pool, handles.hub, delivery);
        let git = git_host(pool, &reads, handles.hub, delivery);
        let receipts = receipts.with_cutoff(Some(cutoff));
        let tools = NativeTools {
            pool,
            turns: self.turns(),
            edits: &edits,
            receipts: &receipts,
            git: GitOperationOwnership::new(&git),
            services: &services,
            skills,
            catalog: catalog(),
            admission: admission(event, delivery),
            binding: delivery.binding,
            epoch: delivery.scope,
            deadline: delivery.deadline,
        };
        if event.event_type == HookEventType::BeforeTool {
            return before_tool(event, &tools).await;
        }
        if let Some(binding) = delivery.binding
            && matches!(delivery.scope, EpochScope::Remote(_))
            && writes(event)
        {
            tracing::warn!(target: "gobby.hooks", session_id = %binding.session, "{NODE_WRITES_UNATTRIBUTED}");
        }
        after_tool(event, &tools).await
    }
}

/// The end of a delivery's waits, which leaves the configured reserve to finish in.
pub(in super::super) fn settlement_cutoff(
    delivery_deadline: Instant,
    values: &Map<String, Value>,
) -> Instant {
    let reserve = RuleConfig::from_values(values).blocking_call_reserve;
    delivery_deadline
        .checked_sub(reserve)
        .unwrap_or_else(Instant::now)
}

/// The delivery's own reads: its session, project and machine, within its deadline.
fn fact_reads(
    pool: &Arc<Pool>,
    hub: Uuid,
    delivery: ToolDelivery<'_>,
) -> HookFactReads<NodeCheckout> {
    let checkout = NodeCheckout::current();
    HookFactReads::new(
        Arc::clone(pool),
        delivery.scope,
        delivery.project,
        delivery.session(),
        Some(hub),
        delivery.deadline,
        move || checkout.clone(),
    )
}

/// The Git operation host over `reads`, for the same session, machine and deadline.
fn git_host<'r>(
    pool: &Arc<Pool>,
    reads: &'r HookFactReads<NodeCheckout>,
    hub: Uuid,
    delivery: ToolDelivery<'_>,
) -> HubGitOperationHost<'r> {
    HubGitOperationHost::new(
        Arc::clone(pool),
        reads,
        GitOperationScope {
            session_id: delivery.session(),
            machine_id: delivery.machine(hub),
        },
        delivery.deadline,
    )
}

/// The router's catalog from the bundled skill files, loaded once: the bundle never changes.
fn catalog() -> &'static str {
    static CATALOG: OnceLock<&'static str> = OnceLock::new();
    CATALOG.get_or_init(|| bundled_catalog(bundled_skill_files()))
}

/// The router's catalog among `files`; empty, so that a routed call goes through, when it
/// cannot be loaded.
fn bundled_catalog<'a>(files: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> &'a str {
    load_catalog(files, ROUTER).unwrap_or_else(|_| {
        tracing::warn!(target: "gobby.hooks", "{CATALOG_UNAVAILABLE}");
        ""
    })
}

/// The tool admission from the translated event and the door's admission. The project is the
/// door's and the execution id is the adapter's typed request id; neither falls back to the
/// payload.
fn admission(event: &HookEvent, delivery: ToolDelivery<'_>) -> BeforeToolAdmission {
    let metadata = &event.metadata;
    let shell_cwd = if flag(metadata, "_native_shell_cwd_unproven") {
        ShellCwdProof::Unproven {
            read_only: flag(metadata, "_native_shell_read_only"),
            detail: metadata
                .get("_native_shell_cwd_refusal")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    } else {
        ShellCwdProof::ProvenOrNotApplicable
    };
    BeforeToolAdmission {
        session_id: delivery.binding.map(|binding| binding.session),
        project_id: Some(delivery.project.to_string()),
        node_origin: matches!(delivery.scope, EpochScope::Remote(_)),
        shell_cwd,
        native_pre_tool_use: metadata.get("_native_hook_type").and_then(Value::as_str)
            == Some("PreToolUse"),
        grok_subagent_bound: flag(metadata, "_native_subagent_binding"),
        has_progress_tracker: true,
        has_ownership_store: true,
        canonical_read_only: flag(&event.data, "canonical_read_only"),
        // A list, even an empty one, asks for Git ownership; no list asks for none.
        git_operation_roots: event
            .data
            .get("canonical_git_operation_roots")
            .and_then(Value::as_array)
            .map(|roots| {
                roots
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            }),
        execution_id: event.lifecycle.request_id.clone(),
    }
}

/// Whether the settled call may have written: a shell call or a named edit.
fn writes(event: &HookEvent) -> bool {
    let tool = event
        .data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    tool == "Bash" || is_named_edit(&tool.to_lowercase())
}

fn flag(fields: &Map<String, Value>, key: &str) -> bool {
    fields.get(key) == Some(&Value::Bool(true))
}
