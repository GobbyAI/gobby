//! Arguments and boundary checks of the memory write tools. The gateway validates argument
//! types against the descriptors; these checks are the ones Python's tool bodies make.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    store::MemoryType,
    write::policy::{MAX_SUPERSEDES, over_content_cap, py_strip},
};

/// Raw cosine at or above which a create supersedes the existing memory (memory_write.py:42).
pub(super) const AUTO_SUPERSEDE_SIMILARITY: f64 = 0.9;
/// How many neighbours the create probe reports back (memory_write.py:44).
pub(super) const SIMILAR_EXISTING_LIMIT: usize = 5;
const RATIONALE_MAX_CHARS: usize = 500;
pub(super) const RATIONALE_REQUIRED: &str = "rationale_required: one or two sentences on why this \
     memory should be re-served to future sessions (max 500 chars)";
const IMPLEMENTATION_NOTE: &str = "implementation_note";
const EPHEMERAL_TAGS: [&str; 1] = ["build-e2e"];
const EPHEMERAL_MARKERS: [&str; 3] = ["build #epic", "docs test #", "merged into local"];

#[derive(Deserialize)]
pub(super) struct CreateRequest {
    pub content: String,
    pub rationale: Option<String>,
    pub memory_type: Option<String>,
    pub tags: Option<Vec<String>>,
    pub supersedes: Option<Vec<String>>,
    pub session_id: Option<String>,
    pub source_task_id: Option<String>,
    pub created_by_agent: Option<String>,
    #[serde(default)]
    pub is_global: bool,
}

#[derive(Deserialize)]
pub(super) struct UpdateRequest {
    pub memory_id: String,
    pub content: Option<String>,
    pub tags: Option<Vec<String>>,
    pub rationale: Option<String>,
    pub memory_type: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct IdRequest {
    pub memory_id: String,
}

#[derive(Deserialize)]
pub(super) struct MoveRequest {
    pub memory_id: String,
    pub new_project_id: String,
}

pub(super) fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, String> {
    serde_json::from_value(arguments).map_err(|_| "Invalid arguments".to_owned())
}

/// Port of `rationale_error` (memory_write.py:64-79): too long is reported before missing.
pub(super) fn rationale_error(rationale: Option<&str>, required: bool) -> Option<String> {
    let stripped = rationale.map_or("", py_strip);
    let length = stripped.chars().count();
    if length > RATIONALE_MAX_CHARS {
        return Some(format!(
            "rationale_too_long: rationale is {length} characters, over the \
             {RATIONALE_MAX_CHARS}-character limit"
        ));
    }
    (required && stripped.is_empty()).then(|| RATIONALE_REQUIRED.to_owned())
}

/// Port of `normalize_memory_rationale` (memory_write.py:59-61).
pub(super) fn normalize_rationale(rationale: Option<&str>) -> Option<String> {
    let stripped = rationale.map_or("", py_strip);
    (!stripped.is_empty() && stripped.chars().count() <= RATIONALE_MAX_CHARS)
        .then(|| stripped.to_owned())
}

/// Port of `content_cap_error` (memory_write.py:82-90), counted before stripping. The cap is
/// the write policy's.
pub(super) fn content_cap_error(content: &str) -> Option<String> {
    over_content_cap(content)?;
    let length = content.chars().count();
    Some(format!(
        "content_too_long: memory content is {length} characters, over the 3000-character \
         limit; it is rejected, never truncated -- condense it before writing"
    ))
}

/// A create's stored type: `implementation_note` persists as context (memory_write.py:230-233).
pub(super) fn create_type(memory_type: Option<&str>) -> Result<MemoryType, String> {
    match memory_type {
        Some(IMPLEMENTATION_NOTE) => Ok(MemoryType::Context),
        other => memory_type_of(other.unwrap_or("fact")),
    }
}

pub(super) fn update_type(memory_type: Option<&str>) -> Result<Option<MemoryType>, String> {
    memory_type.map(memory_type_of).transpose()
}

fn memory_type_of(value: &str) -> Result<MemoryType, String> {
    serde_json::from_value(Value::from(value)).map_err(|_| "Invalid arguments".to_owned())
}

/// Port of `normalize_supersedes` (memories_crud.py:40-54): canonical, unique and bounded.
pub(super) fn normalize_supersedes(raw_ids: &[String]) -> Result<Vec<Uuid>, String> {
    let mut ids = Vec::new();
    for raw_id in raw_ids {
        let id = Uuid::parse_str(raw_id)
            .map_err(|_| format!("Invalid supersedes memory id: '{raw_id}'"))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.len() > MAX_SUPERSEDES {
        return Err(format!(
            "supersedes accepts at most {MAX_SUPERSEDES} unique memory ids"
        ));
    }
    Ok(ids)
}

/// Port of `is_ephemeral_implementation_note` (sync/memories.py:59-81).
pub(super) fn is_ephemeral_note(content: &str, memory_type: Option<&str>, tags: &[String]) -> bool {
    if memory_type != Some(IMPLEMENTATION_NOTE) {
        return false;
    }
    let tags: Vec<String> = tags
        .iter()
        .map(|tag| py_strip(tag).to_lowercase())
        .filter(|tag| !tag.is_empty())
        .collect();
    let numbered = |tag: &String| {
        tag.strip_prefix('#')
            .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
    };
    if tags
        .iter()
        .any(|tag| EPHEMERAL_TAGS.contains(&tag.as_str()) || numbered(tag))
    {
        return true;
    }
    let content = content.to_lowercase();
    EPHEMERAL_MARKERS
        .iter()
        .any(|marker| content.contains(marker))
}

/// The sequence number of a `#N` reference. Any other form, and a number past the column's
/// range, is not one.
pub(super) fn seq_ref(reference: &str) -> Option<i32> {
    let digits = reference.strip_prefix('#')?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rationale_is_checked_like_python() {
        let long = "x".repeat(501);
        assert_eq!(
            rationale_error(Some(format!("  {long}  ").as_str()), false).as_deref(),
            Some("rationale_too_long: rationale is 501 characters, over the 500-character limit")
        );
        assert_eq!(
            rationale_error(Some("   "), true).as_deref(),
            Some(RATIONALE_REQUIRED)
        );
        assert_eq!(rationale_error(None, false), None);
        assert_eq!(normalize_rationale(Some("  why  ")).as_deref(), Some("why"));
        assert_eq!(normalize_rationale(Some("   ")), None);
    }

    #[test]
    fn content_cap_counts_characters_before_stripping() {
        assert_eq!(content_cap_error(&" ".repeat(3000)), None);
        assert_eq!(
            content_cap_error(&"\u{e9}".repeat(3001)).as_deref(),
            Some(
                "content_too_long: memory content is 3001 characters, over the 3000-character \
                 limit; it is rejected, never truncated -- condense it before writing"
            )
        );
    }

    #[test]
    fn ephemeral_notes_match_python() {
        let tags = |items: &[&str]| {
            items
                .iter()
                .map(|tag| (*tag).to_owned())
                .collect::<Vec<_>>()
        };
        let note = Some("implementation_note");
        assert!(is_ephemeral_note("x", note, &tags(&[" Build-E2E "])));
        assert!(is_ephemeral_note("x", note, &tags(&["#123"])));
        assert!(is_ephemeral_note("Merged into LOCAL main", note, &[]));
        assert!(!is_ephemeral_note(
            "Merged into local main",
            Some("context"),
            &[]
        ));
        assert!(!is_ephemeral_note("x", note, &tags(&["#", "#12a"])));
        assert!(matches!(create_type(note), Ok(MemoryType::Context)));
    }

    #[test]
    fn only_hash_numbers_are_sequence_refs() {
        assert_eq!(seq_ref("#7"), Some(7));
        for other in ["7", "#", "#-1", "#+1", "#7a", "#99999999999"] {
            assert_eq!(seq_ref(other), None, "{other}");
        }
    }
}
