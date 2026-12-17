//! Native AfterTool body (`_tool.py:334-473`): the body orders one port per Python step.

use std::future::Future;

use gobby_ingress::seams::HandlerError;
use gobby_workflows::{
    event::{HookEvent, HookEventType, HookResponse},
    evidence::receipt::BackgroundReceipt,
    templates::{InvisibleCounts, clean_untrusted_value},
};
use serde_json::Value;

use super::unavailable;

/// One method per `handle_after_tool` step. A port owns the gates Python reads from its
/// managers (no session manager, no database) and the guards inside Python's helpers.
pub trait AfterToolPorts: Sync {
    /// `_resume_turn_lifecycle(event, tool="finish")`; Python's helper logs its failures.
    fn resume_turn(&self, event: &HookEvent, session_id: &str) -> impl Future<Output = ()> + Send;

    /// `track_tool_outcome` into session variables.
    fn track_tool_outcome(
        &self,
        event: &HookEvent,
        session_id: &str,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `_record_autonomous_tool_progress` (`_tool.py:475`); Python's helper logs its failures.
    fn record_tool_progress(
        &self,
        event: &HookEvent,
        session_id: &str,
        tool_name: &str,
    ) -> impl Future<Output = ()> + Send;

    /// `schedule_terminal_handoff_delivery`.
    fn schedule_handoff_delivery(
        &self,
        event: &HookEvent,
        session_id: &str,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `normalize_tool_fields` with `applies_rewritten_input(event.source)`.
    fn normalize_tool_fields(
        &self,
        event: &mut HookEvent,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `str(tool_name).lower() in EDIT_TOOLS`.
    fn is_edit_tool(&self, tool_name: &str) -> bool;

    /// `_receipt_job_tree`.
    fn receipt_job_tree(
        &self,
        event: &HookEvent,
        session_id: &str,
    ) -> impl Future<Output = Result<Option<String>, HandlerError>> + Send;

    /// `_record_worktree_shell_writes`.
    fn record_worktree_shell_writes(
        &self,
        event: &HookEvent,
        session_id: &str,
        job_tree: Option<&str>,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `_record_successful_file_mutation`.
    fn record_file_mutation(
        &self,
        event: &HookEvent,
        session_id: &str,
        is_canonical_edit: bool,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `_adopt_shell_writes`.
    fn adopt_shell_writes(
        &self,
        event: &HookEvent,
        session_id: &str,
        job_tree: Option<&str>,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `_release_worktree_edit_calls`.
    fn release_worktree_edit_calls(
        &self,
        event: &HookEvent,
        session_id: &str,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `SessionVariableManager.defer_git_operation_call`.
    fn defer_git_operation_call(
        &self,
        session_id: &str,
        execution_id: &str,
        receipt: &BackgroundReceipt,
        job_tree: Option<&str>,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `SessionVariableManager.finish_git_operation_call`.
    fn finish_git_operation_call(
        &self,
        session_id: &str,
        execution_id: &str,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `TaskToolBindings(...).complete(event)`.
    fn complete_task_bindings(
        &self,
        event: &HookEvent,
        session_id: &str,
    ) -> impl Future<Output = Result<(), HandlerError>> + Send;

    /// `clean_untrusted_value` over the native tool output; the payload is never changed.
    fn scan_tool_output(&self, tool_name: &str, output: &Value) -> InvisibleCounts {
        clean_untrusted_value(output, tool_name == "Read", tool_name == "Bash", false)
            .map(|(_, counts)| counts)
            .unwrap_or_default()
    }
}

pub async fn after_tool(
    _event: &mut HookEvent,
    _ports: &impl AfterToolPorts,
) -> Result<HookResponse, HandlerError> {
    Err(unavailable(HookEventType::AfterTool))
}

#[cfg(test)]
#[path = "after_tool/tests.rs"]
mod tests;
