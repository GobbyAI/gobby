use std::sync::{Arc, OnceLock};

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::route_family::BoxFut;
use gobby_memory::{MemoryFamily, mcp::descriptors::descriptors};
use gobby_pipelines::executor::MemoryStepAudit;
use serde_json::Value;

use super::{BoundDispatch, Lease, PolicyError, memory_write_policy};
use crate::mcp::dispatch::CanonicalCall;

pub(crate) fn attach_step_audit(
    bound: &BoundDispatch,
    audit: MemoryStepAudit,
) -> Result<(), PolicyError> {
    bound
        .receipt
        .memory_audit
        .set(audit)
        .map_err(|_| PolicyError::Refused)
}

/// Execute a native Memory write using the classification of this exact live call.
pub async fn dispatch_memory_write(
    memory: &MemoryFamily,
    context: &ToolContext,
    call: &CanonicalCall,
) -> Result<Option<Value>, PolicyError> {
    if call.server != MemoryWriteFamily::SERVER {
        return Err(PolicyError::Refused);
    }
    let policy = memory_write_policy(context, call)?;
    // The live receipt was checked against this exact call before looking at the audit.
    let receipt = context
        .dispatch_authority
        .as_ref()
        .and_then(|authority| authority.receipt::<Lease>())
        .and_then(|lease| lease.0.upgrade())
        .ok_or(PolicyError::Refused)?;
    let arguments = Value::Object(call.arguments.clone());
    let Some(audit) = receipt.memory_audit.get() else {
        return Ok(memory
            .write_tool_with_policy(&call.tool, context, arguments, policy)
            .await);
    };
    let opened = OnceLock::new();
    let opened_target = &opened;
    let before_write = move |target| -> BoxFut<'_, bool> {
        Box::pin(async move {
            audit.open(&call.server, &call.tool, target).await.is_ok()
                && opened_target.set(target).is_ok()
        })
    };
    let reply = memory
        .write_tool_before_effect(&call.tool, context, arguments, policy, Some(&before_write))
        .await;
    if let (Some(target), Some(reply)) = (opened.get(), &reply) {
        audit.settle(reply, *target).await;
    }
    Ok(reply)
}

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
                            async move { write(&memory, tool, &context, arguments).await }
                        },
                    )
                    .brief(descriptor.brief),
                )
            })
            .collect();
        ToolServer::new(Self::SERVER, "Memory write tools", tools)
    }
}

/// Python's server description (memory.py).
const DESCRIPTION: &str = "Memory management - create_memory, search_memories, \
    review_task_memories, delete_memory, get_related_memories";

/// Every Memory tool, for registration with the shared gateway.
///
/// Registration lists the tools on Proxy (compiled default). Only an isolated harness's native
/// selection routes them here. Production borrows the front door's `MEMORY`, which binds no
/// records and no dream service, so every tool refuses before reaching a store.
pub struct MemoryToolsFamily {
    memory: &'static MemoryFamily,
}

impl MemoryToolsFamily {
    pub fn new(memory: &'static MemoryFamily) -> Self {
        Self { memory }
    }
}

impl ToolFamily for MemoryToolsFamily {
    fn server(&self) -> ToolServer {
        let memory = self.memory;
        let tools = descriptors()
            .into_iter()
            .map(|descriptor| {
                let tool = descriptor.name;
                ToolDefinition::from_input_schema(
                    tool,
                    descriptor.description,
                    descriptor.input_schema,
                    move |context: ToolContext, arguments: Value| async move {
                        call(memory, tool, &context, arguments).await
                    },
                )
                .brief(descriptor.brief)
                .read_only(read_only(tool))
            })
            .collect();
        ToolServer::new(MemoryWriteFamily::SERVER, DESCRIPTION, tools)
    }
}

/// Python's read-only flags (memory.py, memory_dream.py).
fn read_only(tool: &str) -> bool {
    MemoryFamily::dream_tool_read_only(tool).unwrap_or(matches!(
        tool,
        "list_memories" | "get_related_memories" | "memory_stats" | "search_knowledge_graph"
    ))
}

async fn call(
    memory: &MemoryFamily,
    tool: &'static str,
    context: &ToolContext,
    arguments: Value,
) -> Result<Value, ToolError> {
    if MemoryFamily::dream_tool_read_only(tool).is_some() {
        return memory.dispatch_dream_tool(tool, context, arguments).await;
    }
    if MemoryFamily::is_write_tool(tool) {
        return write(memory, tool, context, arguments).await;
    }
    let reply = match tool {
        "get_related_memories" => {
            return memory.dispatch_related_memories(context, arguments).await;
        }
        "search_knowledge_graph" => {
            return memory.dispatch_mem2_read(tool, context, arguments).await;
        }
        "densify_knowledge_graph_cooccurrence"
        | "rebuild_crossrefs"
        | "rebuild_knowledge_graph"
        | "recluster_knowledge_graph_entities"
        | "reindex_embeddings" => {
            return memory
                .dispatch_mem2_maintenance(tool, context, arguments)
                .await;
        }
        // These take the whole verified context, not only the caller's project.
        "get_memory"
        | "review_task_memories"
        | "surface_memories"
        | "backup_memories"
        | "restore_memories" => memory.write_tool_fixture(tool, context, arguments).await,
        "list_memories" | "search_memories" | "memory_stats" => {
            memory
                .read_tool_fixture(tool, context.project_id.as_deref(), arguments)
                .await
        }
        _ => None,
    };
    reply.ok_or_else(inactive)
}

/// A write passes the policy for its exact verified call before it reaches the Memory family.
async fn write(
    memory: &MemoryFamily,
    tool: &'static str,
    context: &ToolContext,
    arguments: Value,
) -> Result<Value, ToolError> {
    let Value::Object(arguments) = arguments else {
        return Err(ToolError::InvalidArguments(
            "Memory write arguments must be an object".into(),
        ));
    };
    let call = CanonicalCall {
        server: MemoryWriteFamily::SERVER.into(),
        tool: tool.into(),
        arguments,
    };
    dispatch_memory_write(memory, context, &call)
        .await
        .map_err(|_| ToolError::Failed {
            code: "FORBIDDEN".into(),
            message: "Memory write policy refused".into(),
        })?
        .ok_or_else(inactive)
}

fn inactive() -> ToolError {
    ToolError::Failed {
        code: DomainErrorClass::Unavailable.as_str().into(),
        message: "Memory tools are not active".into(),
    }
}
