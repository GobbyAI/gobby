//! Inert descriptors for the shared memory tool server.

use serde_json::Value;

/// A public tool's metadata, without a handler or registration.
pub struct MemoryToolDescriptor {
    pub name: &'static str,
    pub brief: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

impl MemoryToolDescriptor {
    /// Hash of the public description and input schema, as in the Python gateway.
    pub fn definition_hash(&self) -> String {
        gobby_core::mcp::definition_hash(self.description, &self.input_schema)
    }
}

/// The catalog in Python registration order; serving still requires bound handlers.
pub fn descriptors() -> Vec<MemoryToolDescriptor> {
    Vec::new()
}
