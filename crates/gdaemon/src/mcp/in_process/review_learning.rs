//! The dormant review-learning tool server over the Memory family's handlers.
//!
//! Registration lists the six tools on Proxy (compiled default). Only an isolated harness's
//! native selection routes them here. Production borrows the front door's `MEMORY`, which
//! binds no records, so every tool answers unavailable before reaching a store.

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_memory::MemoryFamily;
use gobby_memory::mcp::descriptors::MemoryToolDescriptor;
use gobby_memory::mcp::review_context::recall_context_descriptor;
use gobby_memory::mcp::review_files::recall_for_files_descriptor;
use gobby_memory::mcp::review_record::record_lesson_descriptor;
use gobby_memory::mcp::review_retire::retire_lesson_descriptor;
use gobby_memory::mcp::review_tools::{list_check_keys_descriptor, recall_by_class_descriptor};
use serde_json::{Value, json};

/// Python's server description (review_learning.py).
const DESCRIPTION: &str = "Review signal learning - recall lessons and record confirmed findings";

/// Which Memory entry a tool calls: reads take the caller's project, writes the whole verified
/// context.
#[derive(Clone, Copy)]
enum Entry {
    Read,
    Write,
}

/// The review-learning tools for registration with the shared gateway.
pub struct ReviewLearningFamily {
    memory: &'static MemoryFamily,
}

impl ReviewLearningFamily {
    pub const SERVER: &str = "gobby-review-learning";

    pub fn new(memory: &'static MemoryFamily) -> Self {
        Self { memory }
    }

    fn tool(&self, descriptor: MemoryToolDescriptor, entry: Entry) -> ToolDefinition {
        let memory = self.memory;
        let name = descriptor.name;
        ToolDefinition::from_input_schema(
            name,
            descriptor.description,
            descriptor.input_schema,
            move |context: ToolContext, arguments: Value| async move {
                if matches!(context.caller, Some(ToolCaller::ApiKey { .. }))
                    && context.project_id.is_none()
                    && context.session_id.is_none()
                    && arguments["session_id"].as_str().is_none_or(str::is_empty)
                {
                    return Ok(json!({
                        "success": false,
                        "error": "Review-learning requires a project context or resolvable session_id",
                    }));
                }
                let reply = match entry {
                    Entry::Read => {
                        memory
                            .read_tool_fixture(name, context.project_id.as_deref(), arguments)
                            .await
                    }
                    Entry::Write => memory.write_tool_fixture(name, &context, arguments).await,
                };
                reply.ok_or_else(|| ToolError::Failed {
                    code: DomainErrorClass::Unavailable.as_str().into(),
                    message: "Review-learning tools are not active".into(),
                })
            },
        )
        .brief(descriptor.brief)
    }
}

impl ToolFamily for ReviewLearningFamily {
    fn server(&self) -> ToolServer {
        // Python's listing order and read-only flags (review_learning.py).
        let tools = [
            (recall_context_descriptor(), Entry::Read, false),
            (recall_for_files_descriptor(), Entry::Read, true),
            (recall_by_class_descriptor(), Entry::Read, true),
            (list_check_keys_descriptor(), Entry::Read, true),
            (retire_lesson_descriptor(), Entry::Write, false),
            (record_lesson_descriptor(), Entry::Write, false),
        ]
        .into_iter()
        .map(|(descriptor, entry, read_only)| self.tool(descriptor, entry).read_only(read_only))
        .collect();
        ToolServer::new(Self::SERVER, DESCRIPTION, tools)
    }
}
