//! The dormant review-learning tool server over the Memory family's handlers.

use gobby_core::mcp::{ToolFamily, ToolServer};
use gobby_memory::MemoryFamily;

/// The review-learning tools for registration with the shared gateway.
pub struct ReviewLearningFamily;

impl ReviewLearningFamily {
    pub const SERVER: &str = "gobby-review-learning";

    pub fn new(_memory: &'static MemoryFamily) -> Self {
        Self
    }
}

impl ToolFamily for ReviewLearningFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(Self::SERVER, "", Vec::new())
    }
}
