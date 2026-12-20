//! What a session was already shown, for the memory index and the review lessons
//! (src/gobby/workflows/engine/injection_tracking.py), and the text an inline result injects
//! through that record (`_append_injected_mcp_result`, mcp_injections.py:446-489).
//!
//! The record holds the committed values read for the session the calls run as, and stages what
//! it shows. Later calls of the same delivery see the staged values. Staged values commit only
//! when the delivery is acknowledged.
//!
//! RED stub: nothing is filtered, nothing is staged and no text is injected.

use serde_json::{Map, Value as Json};
use uuid::Uuid;

use super::injected_text::Malformed;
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

/// One delivery's record of shown items.
#[derive(Clone, Default)]
#[expect(
    dead_code,
    reason = "RED stub: GREEN 5161 reads the session and committed values"
)]
pub struct ShownItems {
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

    /// The memories not fetched and not shown within `reshow` surfacings, stamped as shown.
    pub fn new_memories(&mut self, memories: &[Json], _reshow: i64) -> Vec<Map<String, Json>> {
        objects(memories)
    }

    /// The lessons not shown before, recorded as shown.
    pub fn new_lessons(&mut self, lessons: &[Json]) -> Vec<Map<String, Json>> {
        objects(lessons)
    }

    /// The text an inline result injects, or `None` (mcp_injections.py:446-489). A memory-backed
    /// object result goes through the record; any other result takes the discovery format.
    pub fn inline_text(
        &mut self,
        _server: &str,
        _tool: &str,
        _result: &Json,
    ) -> Result<Option<String>, Malformed> {
        Ok(None)
    }

    /// Removes and returns what this record staged.
    pub fn take_staged(&mut self) -> StagedEffects {
        std::mem::take(&mut self.staged)
    }
}

fn objects(entries: &[Json]) -> Vec<Map<String, Json>> {
    entries
        .iter()
        .filter_map(Json::as_object)
        .cloned()
        .collect()
}
