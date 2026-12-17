use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_memory::{MemoryFamily, mcp::descriptors::descriptors};
use serde_json::Value;

use super::dispatch_memory_write;
use crate::mcp::dispatch::CanonicalCall;

/// The Memory write tools for explicit registration by their owning activation.
pub struct MemoryWriteFamily {
    memory: Arc<MemoryFamily>,
    dream_tools: bool,
}

impl MemoryWriteFamily {
    pub const SERVER: &str = "gobby-memory";

    pub fn new(memory: Arc<MemoryFamily>) -> Self {
        Self {
            memory,
            dream_tools: false,
        }
    }

    /// Include the dream selectors when their activation owns this registry.
    pub fn with_dream_tools(mut self) -> Self {
        self.dream_tools = true;
        self
    }
}

impl ToolFamily for MemoryWriteFamily {
    fn server(&self) -> ToolServer {
        let tools = descriptors()
            .into_iter()
            .filter_map(|descriptor| {
                let tool = descriptor.name;
                if self.dream_tools
                    && let Some(read_only) = MemoryFamily::dream_tool_read_only(tool)
                {
                    let memory = Arc::clone(&self.memory);
                    return Some(
                        ToolDefinition::from_input_schema(
                            tool,
                            descriptor.description,
                            descriptor.input_schema,
                            move |context, arguments| {
                                let memory = Arc::clone(&memory);
                                async move {
                                    memory.dispatch_dream_tool(tool, &context, arguments).await
                                }
                            },
                        )
                        .brief(descriptor.brief)
                        .read_only(read_only),
                    );
                }
                if !MemoryFamily::is_write_tool(tool) {
                    return None;
                }
                let memory = Arc::clone(&self.memory);
                Some(
                    ToolDefinition::from_input_schema(
                        tool,
                        descriptor.description,
                        descriptor.input_schema,
                        move |context, arguments| {
                            let memory = Arc::clone(&memory);
                            async move {
                                let Value::Object(arguments) = arguments else {
                                    return Err(ToolError::InvalidArguments(
                                        "Memory write arguments must be an object".into(),
                                    ));
                                };
                                let call = CanonicalCall {
                                    server: Self::SERVER.into(),
                                    tool: tool.into(),
                                    arguments,
                                };
                                dispatch_memory_write(&memory, &context, &call)
                                    .await
                                    .map_err(|_| ToolError::Failed {
                                        code: "FORBIDDEN".into(),
                                        message: "Memory write policy refused".into(),
                                    })?
                                    .ok_or(ToolError::UnknownTool {
                                        server: call.server,
                                        tool: call.tool,
                                    })
                            }
                        },
                    )
                    .brief(descriptor.brief),
                )
            })
            .collect();
        ToolServer::new(Self::SERVER, "Memory write tools", tools)
    }
}
