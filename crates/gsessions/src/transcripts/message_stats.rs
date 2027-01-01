use std::collections::HashSet;

use gobby_core::admission::py_strip;
use serde::{Deserialize, Serialize};

use super::parser::CliFormat;
use super::protocol::{ParsedMessage, TranscriptRecord};
use super::render_blocks::skip_render;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct MessageStats {
    pub message_count: usize,
    pub turn_count: usize,
    pub tool_call_count: usize,
    #[serde(deserialize_with = "Option::deserialize")]
    pub last_assistant_content: Option<String>,
}

pub fn compute_message_stats(format: CliFormat, records: &[TranscriptRecord]) -> MessageStats {
    let mut stats = MessageStats::default();
    let mut agy_call_ids = HashSet::new();
    for record in records {
        let message = match record {
            TranscriptRecord::Message(message) => message,
            TranscriptRecord::ToolEvent(event) => {
                if format == CliFormat::Agy
                    && event.phase == "begin"
                    && let Some(id) = event.call_id.as_deref().filter(|id| !id.is_empty())
                    && agy_call_ids.insert(id)
                {
                    stats.tool_call_count += 1;
                }
                continue;
            }
            TranscriptRecord::GroupEnd => continue,
        };
        stats.record_message(message);
    }
    stats
}

impl MessageStats {
    /// Adds the counts of the records that follow.
    pub(crate) fn extend(&mut self, next: Self) {
        self.message_count += next.message_count;
        self.turn_count += next.turn_count;
        self.tool_call_count += next.tool_call_count;
        self.last_assistant_content = next
            .last_assistant_content
            .or(self.last_assistant_content.take());
    }

    pub(super) fn record_message(&mut self, message: &ParsedMessage) {
        if message.content_type == "turn_completed" {
            self.turn_count += 1;
        }
        if skip_render(&message.content_type) {
            return;
        }
        self.message_count += 1;
        if message.role == "assistant" && message.content_type == "text" {
            if !matches!(message.source.as_deref(), Some("agy" | "grok")) {
                self.turn_count += 1;
            }
            if let Some(text) = message
                .content
                .as_str()
                .map(py_strip)
                .filter(|text| !text.is_empty())
            {
                let start = text
                    .char_indices()
                    .rev()
                    .nth(499)
                    .map_or(0, |(index, _)| index);
                self.last_assistant_content = Some(text[start..].to_owned());
            }
        }
        if message
            .tool_name
            .as_deref()
            .is_some_and(|name| !name.is_empty())
        {
            self.tool_call_count += 1;
        }
    }
}
