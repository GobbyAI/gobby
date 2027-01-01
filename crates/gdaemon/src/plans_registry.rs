//! Native registrations for the plan registry. Routing selects Python by default.

mod coverage_snapshot;
mod review_rounds;
mod service;

use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

const SERVER: &str = "gobby-plans";
const DESCRIPTION: &str = "Plan management - DB-backed plan registry and coverage manifests";
const PROJECT_FORMS: &str = "project name, UUID, or absolute path of a registered project's checkout (main checkout or linked worktree)";
const PROJECT: &str = "Accepts a project name, UUID, or absolute path of a registered project's checkout (main checkout or linked worktree).";

pub(crate) struct PlansTools(
    pub Arc<Pool>,
    pub tokio::sync::watch::Receiver<gobby_core::family::ConfigEpoch>,
);

#[derive(Clone, Copy)]
enum Verb {
    Create,
    Get,
    List,
    Archive,
    UpdateHash,
    Regenerate,
    Delete,
    Validate,
    ListReviewEvidence,
}

impl Verb {
    fn is_write(self) -> bool {
        !matches!(
            self,
            Self::Get | Self::List | Self::Validate | Self::ListReviewEvidence
        )
    }

    fn default_error(self) -> &'static str {
        match self {
            Self::Create => "create_plan_failed",
            Self::Get => "get_plan_failed",
            Self::List => "list_plans_failed",
            Self::Archive => "archive_plan_failed",
            Self::UpdateHash => "update_plan_hash_failed",
            Self::Regenerate => "regenerate_manifest_failed",
            Self::Delete => "invalid_ref",
            Self::Validate => "invalid_plan_path",
            Self::ListReviewEvidence => "review_evidence_failed",
        }
    }

    fn definition(self) -> (&'static str, &'static str, Value) {
        let project = json!({"type": "string", "description": PROJECT});
        let text = json!({"type": "string"});
        let kind = json!({"type": "string", "enum": ["implementation", "strategy"]});
        let plan = || {
            json!({"type": "object", "properties": {
                "plan_id": text, "project": project
            }, "required": ["plan_id"]})
        };
        match self {
            Self::Create => (
                "create_plan",
                "Register a new plan and emit its initial coverage manifest.",
                json!({"type": "object", "properties": {
                    "plan_id": text, "plan_path": text, "plan_kind": kind,
                    "root_task_ref": text, "project": project,
                    "reactivate": {"type": "boolean", "default": false}
                }, "required": ["plan_id", "plan_path"]}),
            ),
            Self::Get => (
                "get_plan",
                "Get a plan row by plan_id or root task ref.",
                json!({"type": "object", "properties": {
                    "plan_id_or_ref": text, "project": project,
                    "required": {"type": "boolean", "default": true,
                        "description": "False returns plan=null only when no registered plan exists."}
                }, "required": ["plan_id_or_ref"]}),
            ),
            Self::List => (
                "list_plans",
                "List plans with optional state, kind, and project filters.",
                json!({"type": "object", "properties": {
                    "state": {"type": "string", "enum": ["active", "archived"]},
                    "plan_kind": kind,
                    "project": project
                }}),
            ),
            Self::Archive => (
                "archive_plan",
                "Archive a plan, move its file to completed, and remove its coverage manifest.",
                json!({"type": "object", "properties": {
                    "plan_id": text, "reason": text, "project": project
                }, "required": ["plan_id"]}),
            ),
            Self::UpdateHash => (
                "update_plan_hash",
                "Recompute a plan hash and regenerate coverage if it changed. A project naming a registered linked worktree or clone reads that checkout's plan, writes its coverage manifest there, and sets the registry hash to that plan's hash. Unregistered or foreign-project checkouts fail with invalid_project.",
                plan(),
            ),
            Self::Regenerate => (
                "regenerate_coverage_manifest",
                "Regenerate the managed coverage manifest for a plan. A project naming a registered linked worktree or clone writes the manifest into that checkout; the registry hash must match that checkout's plan, so run update_plan_hash for the checkout first.",
                plan(),
            ),
            Self::Delete => (
                "delete_plan",
                "Hard-delete a plan row and remove its managed coverage manifest.",
                plan(),
            ),
            Self::Validate => (
                "validate_plan",
                "Validate a plan file against the Plan-Coverage Contract. Mirrors gobby-tasks-ops:validate_plan_file so plan-related callers do not have to cross server boundaries.",
                json!({"type": "object", "properties": {
                    "plan_file": {"type": "string", "description":
                        "Plan file path (absolute or relative to the caller project root)"},
                    "project": project,
                    "mode": {"type": "string", "enum": ["standard", "expansion"]}
                }, "required": ["plan_file"]}),
            ),
            Self::ListReviewEvidence => (
                "list_plan_review_evidence",
                "List recent plan review evidence for the verified caller project.",
                json!({"type": "object", "properties": {
                    "plan_path": text,
                    "live": {"type": "boolean", "default": false},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 50}
                }}),
            ),
        }
    }
}

impl ToolFamily for PlansTools {
    fn server(&self) -> ToolServer {
        let definitions = [
            Verb::Create,
            Verb::Get,
            Verb::List,
            Verb::Archive,
            Verb::UpdateHash,
            Verb::Regenerate,
            Verb::Delete,
            Verb::Validate,
            Verb::ListReviewEvidence,
        ]
        .into_iter()
        .map(|verb| {
            let pool = Arc::clone(&self.0);
            let config = self.1.clone();
            let (name, description, schema) = verb.definition();
            ToolDefinition::from_input_schema(name, description, schema, move |context, args| {
                let limit = gobby_core::config::plan_file_limit::effective(
                    config
                        .borrow()
                        .active_values
                        .get(gobby_core::config::plan_file_limit::KEY),
                );
                service::dispatch(Arc::clone(&pool), verb, context, args, limit)
            })
            .read_only(!verb.is_write())
        })
        .chain(std::iter::once(coverage_snapshot::definition(&self.0)))
        .chain(review_rounds::definitions(&self.0, &self.1))
        .collect();
        ToolServer::new(SERVER, DESCRIPTION, definitions)
    }
}
