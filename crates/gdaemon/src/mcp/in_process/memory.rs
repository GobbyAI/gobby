use std::sync::Arc;

use gobby_core::mcp::{ToolFamily, ToolServer};
use gobby_memory::MemoryFamily;

/// The Memory write tools for explicit registration by their owning activation.
pub struct MemoryWriteFamily {
    _memory: Arc<MemoryFamily>,
}

impl MemoryWriteFamily {
    pub const SERVER: &str = "gobby-memory";

    pub fn new(memory: Arc<MemoryFamily>) -> Self {
        Self { _memory: memory }
    }
}

impl ToolFamily for MemoryWriteFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(Self::SERVER, "Memory write tools", Vec::new())
    }
}
