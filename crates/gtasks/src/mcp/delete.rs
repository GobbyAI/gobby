//! `delete_task` for the calling session (`tasks/_lifecycle_delete.py:19-66`).
//!
//! RED 3651 registers the descriptor only: the call still refuses until GREEN 3652 binds the
//! authorized delete over the machine and the vacated-parent evaluator this module receives.

use std::sync::Arc;

use gobby_core::mcp::ToolDefinition;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::descriptors::{DELETE_TASK_BRIEF, DELETE_TASK_DESCRIPTION};
use super::write::DeleteTask;
use super::{raised, tool};
use crate::closure::ClosureEvaluator;

pub(super) fn tools(
    pool: &Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Vec<ToolDefinition> {
    let _ = (current_machine, evaluator);
    vec![tool::<DeleteTask, _, _>(
        pool,
        "delete_task",
        DELETE_TASK_DESCRIPTION,
        DELETE_TASK_BRIEF,
        |_, _, _| async { Err::<Value, _>(raised("delete_task waits on GREEN 3652")) },
    )]
}
