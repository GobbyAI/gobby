//! Workspace-private chat conversation storage and route family.

pub mod acp_lifecycle;
mod admission;
mod attachment_view;
pub mod caller_turn;
mod cleanup;
pub use cleanup::{ChatAttachmentMutation, clear_history_in};
pub mod cli_attachments;
pub mod codex_items;
pub mod family;
pub mod hosts;
pub mod lifecycle;
mod query;
pub mod resume_read;
mod routes;
pub mod runtime_health;
pub mod session_create;
pub mod speech;
pub mod store;
pub mod sweep;
pub mod tool_approval;
pub mod turn_hooks;
pub mod turn_output;
mod turn_storage;
pub mod voice_admission;
pub mod wire;
pub mod ws_config;
pub mod ws_decisions;
pub mod ws_handoff;
pub mod ws_heartbeat;
mod ws_lifecycle;
pub mod ws_observe;
pub mod ws_reconnect;
mod ws_retirement;
pub mod ws_turn;

pub use admission::NodeHistoryDelete;
pub use cleanup::HistoryDeleteWaitObserver;
pub use family::{CHAT, ChatFamily, ConfinedHistory};

/// Build the Gobby session context that survives provider compaction.
pub fn build_compaction_context(
    session_ref: &str,
    project_id: Option<&str>,
    cwd: Option<&str>,
    source: Option<&str>,
) -> String {
    let mut context = format!("Gobby Session ID: {session_ref}");
    for (label, value) in [
        ("\nProject ID: ", project_id),
        ("\nWorking directory: ", cwd),
        ("\nSource: ", source),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            context.push_str(label);
            context.push_str(value);
        }
    }
    context.push_str("\nUse session_id in MCP tool calls (gobby-tasks, gobby-memory, etc.)");
    context
}

#[cfg(test)]
mod compaction_tests {
    use super::build_compaction_context;

    #[test]
    fn preserves_session_context_across_compaction() {
        assert_eq!(
            build_compaction_context(
                "demo#12",
                Some("project"),
                Some("/workspace"),
                Some("codex")
            ),
            concat!(
                "Gobby Session ID: demo#12\n",
                "Project ID: project\n",
                "Working directory: /workspace\n",
                "Source: codex\n",
                "Use session_id in MCP tool calls (gobby-tasks, gobby-memory, etc.)"
            )
        );
    }

    #[test]
    fn omits_missing_and_empty_compaction_context_fields() {
        assert_eq!(
            build_compaction_context("demo#12", None, Some(""), None),
            concat!(
                "Gobby Session ID: demo#12\n",
                "Use session_id in MCP tool calls (gobby-tasks, gobby-memory, etc.)"
            )
        );
    }
}
