//! `update_task` for the calling session (`tasks/_crud.py:494-702`).
//!
//! RED 3653 registers the descriptor only: the call still refuses until GREEN 3654 binds the
//! policy-checked update over the machine and the vacated-parent evaluator this module receives.

use std::sync::Arc;

use gobby_core::mcp::ToolDefinition;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::descriptors::{UPDATE_TASK_BRIEF, UPDATE_TASK_DESCRIPTION, UPDATE_TASK_SCHEMA};
use super::{raised, recorded, tool};
use crate::closure::ClosureEvaluator;

recorded!(UpdateTask, UPDATE_TASK_SCHEMA);

pub(super) fn tools(
    pool: &Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Vec<ToolDefinition> {
    let _ = (current_machine, evaluator);
    vec![tool::<UpdateTask, _, _>(
        pool,
        "update_task",
        UPDATE_TASK_DESCRIPTION,
        UPDATE_TASK_BRIEF,
        |_, _, _| async { Err::<Value, _>(raised("update_task waits on GREEN 3654")) },
    )]
}
