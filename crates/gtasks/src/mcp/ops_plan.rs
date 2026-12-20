//! The dormant `gobby-tasks-ops` `validate_plan_file`
//! (`mcp_proxy/tools/tasks/_expansion_registry.py:820-862`).
//!
//! RED 5273 stub: the tool is listed at Python's place with Python's descriptor; its answer is a
//! placeholder until GREEN 5274.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Arguments, Fragment, HubConnector, OPS_DESCRIPTION, OPS_SERVER, Slot, recorded, tool};

recorded!(ValidatePlanFile, VALIDATE_PLAN_FILE_SCHEMA);

const VALIDATE_PLAN_FILE_DESCRIPTION: &str = "Validate a Plan-Coverage Contract plan file.";
const VALIDATE_PLAN_FILE_BRIEF: &str =
    "Validate a Plan-Coverage Contract plan file. Requires: plan_file";
const VALIDATE_PLAN_FILE_SCHEMA: &str = r#"{"type":"object","properties":{"plan_file":{"type":"string","description":"Plan file path"}},"required":["plan_file"]}"#;

/// The tool at its listing place, after the expansion tools Python registers before it.
pub(super) fn fragment(pool: Arc<Pool>, current_machine: Uuid, connect: HubConnector) -> Fragment {
    Fragment {
        slot: Slot::OpsExpansion,
        family: Box::new(PlanFile {
            pool,
            current_machine,
            connect,
        }),
    }
}

struct PlanFile {
    pool: Arc<Pool>,
    current_machine: Uuid,
    connect: HubConnector,
}

impl ToolFamily for PlanFile {
    fn server(&self) -> ToolServer {
        ToolServer::new(OPS_SERVER, OPS_DESCRIPTION, vec![self.tool()])
    }
}

impl PlanFile {
    fn tool(&self) -> ToolDefinition {
        let machine = self.current_machine;
        let connect = Arc::clone(&self.connect);
        tool::<ValidatePlanFile, _, _>(
            &self.pool,
            "validate_plan_file",
            VALIDATE_PLAN_FILE_DESCRIPTION,
            VALIDATE_PLAN_FILE_BRIEF,
            move |pool, context, arguments| {
                validate_plan_file(pool, machine, Arc::clone(&connect), context, arguments)
            },
        )
    }
}

async fn validate_plan_file(
    _pool: Arc<Pool>,
    _current_machine: Uuid,
    _connect: HubConnector,
    _context: ToolContext,
    _arguments: Arguments<ValidatePlanFile>,
) -> Result<Value, ToolError> {
    Ok(json!({"valid": false, "errors": ["validate_plan_file is not implemented"]}))
}
