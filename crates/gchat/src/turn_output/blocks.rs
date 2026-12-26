use serde_json::Value;

use super::{ToolCallEvent, ToolResultEvent};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(crate) struct AssistantBlocks;

impl AssistantBlocks {
    pub(crate) fn append_text(&mut self, _text: &str) {}

    pub(crate) fn append_thinking(&mut self, _text: &str) {}

    pub(crate) fn append_blocks(&mut self, _blocks: &[Value]) {}

    pub(crate) fn append_tool_call(&mut self, _call: &ToolCallEvent) {}

    pub(crate) fn complete_tool_call(&mut self, _result: &ToolResultEvent) {}

    pub(crate) fn blocks(&self) -> &[Value] {
        &[]
    }

    pub(crate) fn visible_text(&self) -> String {
        String::new()
    }
}
