//! What a session was already shown, for the memory index and the review lessons
//! (src/gobby/workflows/engine/injection_tracking.py), and the text an inline result injects
//! through that record (`_append_injected_mcp_result`, mcp_injections.py:446-489).
//!
//! The record holds the committed values read for the session the calls run as, and stages what
//! it shows. Later calls of the same delivery see the staged values. Staged values commit only
//! when the delivery is acknowledged.
//!
//! Differences from Python, both recorded on the task: a record that could not be read stages
//! nothing (Python restarts the sequence at 1, which can turn the stamps back), and a result that
//! fails to format stages nothing (Python keeps what it staged before the raise).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value as Json, json};
use uuid::Uuid;

use super::injected_text::{
    Malformed, discovery_text, empty_payload, memory_index, or_text, review_guidance, truthy,
};
use super::receipt_effects::StagedEffects;

/// `"<memory_id>@<seq>"` stamps, one per rendering; the latest seq per id counts.
pub const SURFACED_MEMORY_IDS: &str = "surfaced_memory_ids";
/// Advances on every successful surfacing, also an empty one.
pub const MEMORY_SURFACE_SEQ: &str = "_memory_surface_seq";
/// `{memory_id, task_id}` records `get_memory` writes; only read here.
pub const ACCESSED_MEMORY_IDS: &str = "accessed_memory_ids";
pub const INJECTED_REVIEW_LESSON_IDS: &str = "injected_review_lesson_ids";
/// How many surfacings pass before a shown, unread memory is shown again.
pub const DEFAULT_RESHOW_AFTER_INJECTIONS: i64 = 5;
/// The session variables the record reads.
pub const RECORD_VARIABLES: [&str; 4] = [
    MEMORY_SURFACE_SEQ,
    ACCESSED_MEMORY_IDS,
    SURFACED_MEMORY_IDS,
    INJECTED_REVIEW_LESSON_IDS,
];

const MEMORY_SERVER: &str = "gobby-memory";
const REVIEW_SERVER: &str = "gobby-review-learning";

/// One delivery's record of shown items.
#[derive(Clone, Default)]
pub struct ShownItems {
    /// The session the record stages for; `None` when it has none or its read failed.
    session: Option<Uuid>,
    committed: Map<String, Json>,
    staged: StagedEffects,
}

impl ShownItems {
    /// The committed `RECORD_VARIABLES` read for `session`.
    pub fn read(session: Uuid, committed: Map<String, Json>) -> Self {
        Self {
            session: Some(session),
            committed,
            staged: StagedEffects::default(),
        }
    }

    /// The read for `session` failed: every item shows and nothing is staged.
    pub fn unread(_session: Uuid) -> Self {
        Self::default()
    }

    /// No session: every item shows and nothing is staged.
    pub fn sessionless() -> Self {
        Self::default()
    }

    /// The memories not fetched and not shown within `reshow` surfacings, stamped as shown. The
    /// sequence advances whether or not one is kept.
    pub fn new_memories(&mut self, memories: &[Json], reshow: i64) -> Vec<Map<String, Json>> {
        let last = self
            .staged_variable(MEMORY_SURFACE_SEQ)
            .or_else(|| self.committed.get(MEMORY_SURFACE_SEQ));
        let seq_now = last.map_or(0, python_int).saturating_add(1);
        let accessed: HashSet<&str> = self
            .committed_list(ACCESSED_MEMORY_IDS)
            .iter()
            .filter_map(|record| record.get("memory_id")?.as_str())
            .collect();
        let mut stamps: HashMap<&str, i64> = HashMap::new();
        let surfaced = self.committed_list(SURFACED_MEMORY_IDS);
        for value in surfaced.iter().chain(self.staged_list(SURFACED_MEMORY_IDS)) {
            let Some((memory_id, seq)) = value.as_str().and_then(|stamp| stamp.rsplit_once('@'))
            else {
                continue;
            };
            if memory_id.is_empty() || seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(seq) = seq.parse::<i64>() else {
                continue;
            };
            let latest = stamps.entry(memory_id).or_insert(0);
            *latest = (*latest).max(seq);
        }

        let mut seen = HashSet::new();
        let kept: Vec<Map<String, Json>> = with_ids(memories, "id")
            .filter(|(memory_id, _)| seen.insert(*memory_id) && !accessed.contains(memory_id))
            .filter(|(memory_id, _)| {
                stamps
                    .get(memory_id)
                    .is_none_or(|stamped| seq_now.saturating_sub(*stamped) >= reshow)
            })
            .map(|(_, memory)| memory.clone())
            .collect();

        let stamped: Vec<String> = kept
            .iter()
            .filter_map(|memory| memory.get("id")?.as_str())
            .map(|memory_id| format!("{memory_id}@{seq_now}"))
            .collect();
        self.stage_appends(SURFACED_MEMORY_IDS, stamped);
        self.stage(StagedEffects {
            session_variables: Some(json!({ MEMORY_SURFACE_SEQ: seq_now })),
            ..StagedEffects::default()
        });
        kept
    }

    /// The lessons not shown before, recorded as shown.
    pub fn new_lessons(&mut self, lessons: &[Json]) -> Vec<Map<String, Json>> {
        let mut already: HashSet<&str> = self
            .committed_list(INJECTED_REVIEW_LESSON_IDS)
            .iter()
            .chain(self.staged_list(INJECTED_REVIEW_LESSON_IDS))
            .filter_map(Json::as_str)
            .collect();
        let kept: Vec<Map<String, Json>> = with_ids(lessons, "memory_id")
            .filter(|(memory_id, _)| already.insert(*memory_id))
            .map(|(_, lesson)| lesson.clone())
            .collect();
        let ids = kept
            .iter()
            .filter_map(|lesson| lesson.get("memory_id")?.as_str())
            .map(str::to_owned)
            .collect();
        self.stage_appends(INJECTED_REVIEW_LESSON_IDS, ids);
        kept
    }

    /// The text an inline result injects, or `None` (mcp_injections.py:446-489). A memory-backed
    /// object result goes through the record; any other result takes the discovery format. A
    /// result that fails to format stages nothing.
    pub fn inline_text(
        &mut self,
        server: &str,
        tool: &str,
        result: &Json,
    ) -> Result<Option<String>, Malformed> {
        if !truthy(result) {
            return Ok(None);
        }
        let before = self.staged.clone();
        let text = self.staging_text(server, tool, result);
        if text.is_err() {
            self.staged = before;
        }
        Ok(text?.filter(|text| !text.is_empty()))
    }

    /// Removes and returns what this record staged.
    pub fn take_staged(&mut self) -> StagedEffects {
        std::mem::take(&mut self.staged)
    }

    fn staging_text(
        &mut self,
        server: &str,
        tool: &str,
        result: &Json,
    ) -> Result<Option<String>, Malformed> {
        if let Json::Object(entries) = result {
            match (server, tool) {
                (MEMORY_SERVER, "surface_memories") => return self.memory_text(tool, entries),
                (REVIEW_SERVER, "recall_review_lessons_for_files") => {
                    return self.lesson_text(tool, result, "matched file");
                }
                (REVIEW_SERVER, "recall_review_lessons_by_class") => {
                    return self.lesson_text(tool, result, "matched lesson class");
                }
                _ => {}
            }
        }
        if (server, tool) == ("gobby-agents", "cancel_stale_helpers") || empty_payload(result) {
            return Ok(None);
        }
        discovery_text(tool, result).map(Some)
    }

    /// `_format_memory_index_result`.
    fn memory_text(
        &mut self,
        tool: &str,
        result: &Map<String, Json>,
    ) -> Result<Option<String>, Malformed> {
        if result.get("success") == Some(&Json::Bool(false)) {
            return Ok(None);
        }
        let trigger = or_text(tool, result.get("trigger"), "turn")?;
        let memories = match result.get("memories") {
            Some(Json::Array(memories)) => memories.as_slice(),
            _ => &[],
        };
        let reshow = result
            .get("reshow_after_injections")
            .map(python_int)
            .filter(|reshow| *reshow >= 1)
            .unwrap_or(DEFAULT_RESHOW_AFTER_INJECTIONS);
        let kept = self.new_memories(memories, reshow);
        if kept.is_empty() {
            return Ok(None);
        }
        memory_index(tool, &trigger, &kept).map(Some)
    }

    /// `_format_review_lessons_result`.
    fn lesson_text(
        &mut self,
        tool: &str,
        result: &Json,
        label: &str,
    ) -> Result<Option<String>, Malformed> {
        if empty_payload(result) {
            return Ok(None);
        }
        let lessons = match result.get("lessons").filter(|value| truthy(value)) {
            None => return Ok(None),
            Some(Json::Array(lessons)) => lessons.as_slice(),
            // A string's characters and an object's keys are never lessons.
            Some(Json::String(_) | Json::Object(_)) => &[],
            Some(_) => {
                return Err(Malformed {
                    tool: tool.to_owned(),
                });
            }
        };
        let kept = self.new_lessons(lessons);
        if kept.is_empty() {
            return Ok(None);
        }
        review_guidance(tool, &kept, label).map(Some)
    }

    fn committed_list(&self, name: &str) -> &[Json] {
        match self.committed.get(name) {
            Some(Json::Array(values)) => values,
            _ => &[],
        }
    }

    fn staged_variable(&self, name: &str) -> Option<&Json> {
        self.staged.session_variables.as_ref()?.get(name)
    }

    fn staged_list(&self, name: &str) -> &[Json] {
        match self
            .staged
            .append_set_variables
            .as_ref()
            .and_then(|appends| appends.get(name))
        {
            Some(Json::Array(values)) => values,
            _ => &[],
        }
    }

    fn stage_appends(&mut self, name: &str, values: Vec<String>) {
        if values.is_empty() {
            return;
        }
        self.stage(StagedEffects {
            append_set_variables: Some(json!({ name: values })),
            ..StagedEffects::default()
        });
    }

    /// Stages `effects` for the record's session; without one nothing is staged.
    fn stage(&mut self, effects: StagedEffects) {
        let Some(session) = self.session else {
            return;
        };
        self.staged = self.staged.merge(&StagedEffects {
            session_id: Some(Json::String(session.to_string())),
            ..effects
        });
    }
}

/// The object entries with a non-empty string `key`, as both filters require.
fn with_ids<'e>(
    entries: &'e [Json],
    key: &'static str,
) -> impl Iterator<Item = (&'e str, &'e Map<String, Json>)> {
    entries.iter().filter_map(move |entry| {
        let entry = entry.as_object()?;
        let id = entry.get(key)?.as_str().filter(|id| !id.is_empty())?;
        Some((id, entry))
    })
}

/// `value if isinstance(value, int) else 0`: a bool counts as 0 or 1, a float or any other value
/// as 0, and an integer past `i64` saturates.
fn python_int(value: &Json) -> i64 {
    match value {
        Json::Bool(flag) => i64::from(*flag),
        Json::Number(number) if number.is_i64() => number.as_i64().unwrap_or(0),
        Json::Number(number) if number.is_u64() => i64::MAX,
        _ => 0,
    }
}
