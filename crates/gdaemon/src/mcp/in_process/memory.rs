use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_memory::{MemoryFamily, mcp::descriptors::descriptors};
use serde_json::Value;

use super::dispatch_memory_write;
use crate::mcp::dispatch::CanonicalCall;

/// The Memory write tools for explicit registration by their owning activation.
pub struct MemoryWriteFamily {
    memory: Arc<MemoryFamily>,
}

impl MemoryWriteFamily {
    pub const SERVER: &str = "gobby-memory";

    pub fn new(memory: Arc<MemoryFamily>) -> Self {
        Self { memory }
    }

    pub fn with_dream_tools(self) -> Self {
        self
    }
}

impl ToolFamily for MemoryWriteFamily {
    fn server(&self) -> ToolServer {
        let tools = descriptors()
            .into_iter()
            .filter(|descriptor| MemoryFamily::is_write_tool(descriptor.name))
            .map(|descriptor| {
                let memory = Arc::clone(&self.memory);
                let tool = descriptor.name;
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
                .brief(descriptor.brief)
            })
            .collect();
        ToolServer::new(Self::SERVER, "Memory write tools", tools)
    }
}
