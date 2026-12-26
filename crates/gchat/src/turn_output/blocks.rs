use serde_json::{Map, Value, json};

use super::{ToolCallEvent, ToolResultEvent};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(crate) struct AssistantBlocks {
    blocks: Vec<Value>,
    visible_text: String,
}

impl AssistantBlocks {
    pub(crate) fn append_text(&mut self, text: &str) {
        self.visible_text.push_str(text);
        self.append_content("text", text);
    }

    pub(crate) fn append_thinking(&mut self, text: &str) {
        self.append_content("thinking", text);
    }

    fn append_content(&mut self, kind: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.blocks.last_mut()
            && last["type"] == kind
            && let Some(Value::String(content)) = last.get_mut("content")
        {
            content.push_str(text);
        } else {
            self.blocks.push(json!({"type": kind, "content": text}));
        }
    }

    pub(crate) fn append_blocks(&mut self, blocks: &[Value]) {
        for block in blocks.iter().filter(|block| block.is_object()) {
            if block["type"] == "text" {
                if let Some(text) = block["content"].as_str() {
                    self.append_text(text);
                }
            } else {
                self.blocks.push(block.clone());
            }
        }
    }

    pub(crate) fn append_tool_call(&mut self, call: &ToolCallEvent) {
        let status = call.display_status();
        let mut fields = Map::from_iter([
            ("id".into(), json!(call.tool_call_id)),
            ("tool_name".into(), json!(call.tool_name)),
            ("server_name".into(), json!(call.server_name)),
            ("tool_type".into(), json!(classify_tool(&call.tool_name))),
            ("status".into(), json!(status)),
            ("arguments".into(), json!(call.arguments)),
        ]);
        if let Some(kind) = call.tool_kind.as_deref().filter(|kind| !kind.is_empty()) {
            fields.insert("tool_kind".into(), json!(kind));
        }
        if let Some(existing) = self.find_tool_call(&call.tool_call_id) {
            if call.arguments.is_empty()
                && existing
                    .get("arguments")
                    .and_then(Value::as_object)
                    .is_some_and(|args| !args.is_empty())
            {
                fields.remove("arguments");
            }
            existing.extend(fields);
            update_tool_content(
                existing,
                call.locations.as_deref(),
                call.content_blocks.as_deref(),
                call.raw_output.as_ref(),
            );
        } else {
            update_tool_content(
                &mut fields,
                call.locations.as_deref(),
                call.content_blocks.as_deref(),
                call.raw_output.as_ref(),
            );
            self.blocks
                .push(json!({"type": "tool_chain", "tool_calls": [fields]}));
        }
    }

    pub(crate) fn complete_tool_call(&mut self, result: &ToolResultEvent) {
        let Some(call) = self.find_tool_call(&result.tool_call_id) else {
            return;
        };
        if result.success {
            call.insert("status".into(), json!("completed"));
            call.insert("result".into(), json!(result.result));
        } else {
            call.insert("status".into(), json!("error"));
            call.insert("error".into(), json!(result.error));
        }
        update_tool_content(
            call,
            result.locations.as_deref(),
            result.content_blocks.as_deref(),
            result.raw_output.as_ref(),
        );
    }

    fn find_tool_call(&mut self, id: &str) -> Option<&mut Map<String, Value>> {
        self.blocks
            .iter_mut()
            .filter(|block| block["type"] == "tool_chain")
            .filter_map(|block| block.get_mut("tool_calls")?.as_array_mut())
            .flatten()
            .filter_map(Value::as_object_mut)
            .find(|call| call.get("id").and_then(Value::as_str) == Some(id))
    }

    #[cfg(test)]
    pub(crate) fn blocks(&self) -> &[Value] {
        &self.blocks
    }

    pub(crate) fn visible_text(&self) -> &str {
        &self.visible_text
    }
}

fn update_tool_content(
    call: &mut Map<String, Value>,
    locations: Option<&[Value]>,
    blocks: Option<&[Value]>,
    raw_output: Option<&Value>,
) {
    if let Some(locations) = locations.filter(|values| !values.is_empty()) {
        call.insert("locations".into(), json!(locations));
    }
    if let Some(blocks) = blocks.filter(|values| !values.is_empty()) {
        if let Some(existing) = call.get_mut("content_blocks").and_then(Value::as_array_mut) {
            existing.extend_from_slice(blocks);
        } else {
            call.insert("content_blocks".into(), json!(blocks));
        }
    }
    if let Some(raw_output) = raw_output.filter(|value| !value.is_null()) {
        call.insert("raw_output".into(), raw_output.clone());
    }
}

fn classify_tool(name: &str) -> &'static str {
    match name.to_lowercase().as_str() {
        "bash" | "sh" | "terminal" | "shell" | "run_command" | "exec_command" => "bash",
        "read" | "read_file" | "cat" => "read",
        "edit" | "write" | "multiedit" | "patch" | "sed" => "edit",
        "grep" | "rg" | "search" => "grep",
        "glob" | "ls" | "list_files" | "find" => "glob",
        name if name.starts_with("mcp__") => "mcp",
        _ => "unknown",
    }
}
