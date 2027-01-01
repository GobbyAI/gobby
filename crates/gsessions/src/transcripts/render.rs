use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::parser::CliFormat;
use super::protocol::{ParsedMessage, TokenUsage, TranscriptRecord};
use super::render_blocks::{
    ContentKey, block, classify_role, content_key, pair_result, process_block, skip_render,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderedBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub content: Value,
    #[serde(deserialize_with = "Option::deserialize")]
    pub tool_calls: Option<Vec<Value>>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub tool_name: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub server_name: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub source: Option<Value>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub raw: Option<Value>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub source_line: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub block_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderedMessage {
    pub id: String,
    pub role: String,
    pub timestamp: String,
    pub content: String,
    pub content_blocks: Vec<RenderedBlock>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub model: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub usage: Option<TokenUsage>,
}

#[derive(Clone, Default)]
pub struct RenderState {
    next_group: usize,
    current: Option<(usize, RenderedMessage)>,
    seen: HashSet<ContentKey>,
    pending: HashMap<String, (usize, usize)>,
    pending_counts: HashMap<usize, usize>,
    closed_owners: HashMap<usize, RenderedMessage>,
    resolved: HashSet<String>,
    /// Where each earlier tool call opened and where the restored group starts, so a late
    /// result for a call before it is dropped instead of opening a group.
    restored: Option<Arc<(BTreeMap<String, usize>, usize)>>,
}

pub fn render_transcript(
    _format: CliFormat,
    session_id: &str,
    records: &[TranscriptRecord],
) -> Vec<RenderedMessage> {
    let mut state = RenderState::default();
    let mut rendered = state.reduce(session_id, records, None);
    if let Some((group, message)) = state.current {
        rendered.insert(group, message);
    }
    rendered.into_values().collect()
}

impl RenderState {
    /// Completed groups, including replacements for groups with a late tool result.
    pub fn append(
        &mut self,
        _format: CliFormat,
        session_id: &str,
        records: &[TranscriptRecord],
    ) -> Vec<RenderedMessage> {
        let restored = self.restored.clone();
        let pre_window = restored.as_deref().map(|(tools, start)| (tools, *start));
        self.reduce(session_id, records, pre_window)
            .into_values()
            .collect()
    }

    /// Resumes inside a group rendered before a restart.
    pub(super) fn restore(
        message: RenderedMessage,
        tool_first_open: BTreeMap<String, usize>,
        group_start: usize,
    ) -> Self {
        let mut state = Self {
            next_group: 1,
            restored: Some(Arc::new((tool_first_open, group_start))),
            ..Self::default()
        };
        for (offset, block) in message.content_blocks.iter().enumerate() {
            for call in block.tool_calls.iter().flatten() {
                let Some(id) = call["id"].as_str() else {
                    continue;
                };
                if call["status"] == "completed" {
                    state.resolved.insert(id.to_owned());
                } else if state.pending.insert(id.to_owned(), (0, offset)).is_none() {
                    *state.pending_counts.entry(0).or_default() += 1;
                }
            }
        }
        state.current = Some((0, message));
        state
    }

    /// The group still open for more records.
    pub(crate) fn current(&self) -> Option<&RenderedMessage> {
        self.current.as_ref().map(|(_, message)| message)
    }

    /// Closes the open group. A tool call still pending in it keeps its owner.
    pub(crate) fn close_current(&mut self) -> Option<(usize, RenderedMessage)> {
        let (group, active) = self.current.take()?;
        if self.pending_counts.contains_key(&group) {
            self.closed_owners.insert(group, active.clone());
        }
        self.seen.clear();
        Some((group, active))
    }

    /// Forgets the open group, as a restored group already delivered is forgotten
    /// (sessions/processor_transcripts.py:194-198).
    pub(crate) fn discard_current(&mut self) {
        self.current = None;
        self.seen.clear();
    }

    pub fn finish(self) -> Option<RenderedMessage> {
        self.current.map(|(_, message)| message)
    }

    pub(super) fn replay(
        &mut self,
        session_id: &str,
        records: &[TranscriptRecord],
        first_open: &BTreeMap<String, usize>,
        window_start: usize,
    ) -> BTreeMap<usize, RenderedMessage> {
        self.reduce(session_id, records, Some((first_open, window_start)))
    }

    fn reduce(
        &mut self,
        session_id: &str,
        records: &[TranscriptRecord],
        pre_window: Option<(&BTreeMap<String, usize>, usize)>,
    ) -> BTreeMap<usize, RenderedMessage> {
        let mut completed = BTreeMap::new();
        for record in records {
            let message = match record {
                TranscriptRecord::Message(message) => message,
                TranscriptRecord::ToolEvent(_) => continue,
                TranscriptRecord::GroupEnd => {
                    completed.extend(self.close_current());
                    continue;
                }
            };
            if skip_render(&message.content_type)
                || self.resolve_known_result(message, &mut completed, pre_window)
            {
                continue;
            }
            let role = classify_role(message);
            if self
                .current
                .as_ref()
                .is_some_and(|(_, active)| starts_group(&active.role, role))
            {
                completed.extend(self.close_current());
            }
            let (group, active) = self.current.get_or_insert_with(|| {
                let group = self.next_group;
                self.next_group += 1;
                (group, start_message(session_id, message, role))
            });
            if matches!(
                message.content_type.as_str(),
                "tool_result" | "mcp_tool_result"
            ) {
                active.content_blocks.push(block(
                    "tool_chain",
                    message.index,
                    Value::Null,
                    Some(vec![super::render_blocks::orphan_result(message)]),
                ));
                continue;
            }
            if active.model.as_deref().is_none_or(str::is_empty)
                && message
                    .model
                    .as_deref()
                    .is_some_and(|model| !model.is_empty())
            {
                active.model.clone_from(&message.model);
            }
            active.usage = active.usage.or(message.usage);
            if content_key(message).is_some_and(|key| !self.seen.insert(key)) {
                continue;
            }
            if let Some(call_id) = process_block(active, message) {
                let owner = (*group, active.content_blocks.len() - 1);
                if let Some((previous, _)) = self.pending.insert(call_id.to_owned(), owner) {
                    self.drop_pending_owner(previous);
                }
                *self.pending_counts.entry(owner.0).or_default() += 1;
            }
        }
        completed
    }

    fn resolve_known_result(
        &mut self,
        message: &ParsedMessage,
        completed: &mut BTreeMap<usize, RenderedMessage>,
        pre_window: Option<(&BTreeMap<String, usize>, usize)>,
    ) -> bool {
        if !matches!(
            message.content_type.as_str(),
            "tool_result" | "mcp_tool_result"
        ) {
            return false;
        }
        let Some(id) = message.tool_use_id.as_deref().filter(|id| !id.is_empty()) else {
            return false;
        };
        let Some((group, offset)) = self.pending.remove(id) else {
            return self.resolved.contains(id)
                || pre_window.is_some_and(|(tools, start)| {
                    tools.get(id).is_some_and(|position| *position < start)
                });
        };
        if let Some((_, owner)) = self.current.as_mut().filter(|(active, _)| *active == group) {
            pair_result(&mut owner.content_blocks[offset], message);
        } else if let Some(owner) = self.closed_owners.get_mut(&group) {
            pair_result(&mut owner.content_blocks[offset], message);
            completed.insert(group, owner.clone());
        }
        self.drop_pending_owner(group);
        self.resolved.insert(id.to_owned());
        true
    }

    fn drop_pending_owner(&mut self, group: usize) {
        if let Some(count) = self.pending_counts.get_mut(&group) {
            *count -= 1;
            if *count == 0 {
                self.pending_counts.remove(&group);
                self.closed_owners.remove(&group);
            }
        }
    }
}

pub(super) fn starts_group(previous_role: &str, role: &str) -> bool {
    previous_role != role || matches!(role, "user" | "system")
}

pub(super) fn rendered_id(session_id: &str, message: &ParsedMessage, role: &str) -> String {
    let session_id = if session_id.is_empty() {
        "no-session"
    } else {
        session_id
    };
    let native_id = message
        .message_id
        .as_deref()
        .filter(|id| !id.is_empty() && role == "assistant");
    match native_id {
        Some(id) => format!("{session_id}-{role}-{id}"),
        None => format!("{session_id}-{role}-{}", message.index),
    }
}

fn start_message(session_id: &str, message: &ParsedMessage, role: &str) -> RenderedMessage {
    RenderedMessage {
        id: rendered_id(session_id, message, role),
        role: role.into(),
        timestamp: message.timestamp.clone(),
        content: String::new(),
        content_blocks: Vec::new(),
        model: message.model.clone(),
        usage: message.usage,
    }
}
