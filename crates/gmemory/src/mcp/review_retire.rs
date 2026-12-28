//! Dormant retirement of an obsolete review lesson: Python's `ReviewLessonRetirement`
//! (class_recall.py:64-145).
//!
//! The project and session are the verified caller's (`scope.rs`). An explicit `session_id`
//! must name that same session, as `record_review_lesson` requires; Python accepts any session
//! of the project. One transaction takes Python's pattern lock, reads every confirmed
//! occurrence of the pattern, retags each through the shared update path, and reads the open
//! guardrail tasks before it commits, so a fault on any row leaves every row confirmed where
//! Python commits row by row. A store fault is logged and answered with
//! "Internal server error", never with its message.

use gobby_core::mcp::ToolContext;
use gobby_tasks::query::{ListFilters, list_tasks_snapshot};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    descriptors::MemoryToolDescriptor,
    review_lesson,
    review_record::{Failure, calling_session, pattern_lock},
    review_tools::error,
    scope::ToolScope,
};
use crate::{
    store::{MemoryStore, MemoryType, StoreError},
    write::{
        policy::py_strip,
        store::{Change, Reach},
    },
};

pub(crate) const RETIRE_LESSON: &str = "retire_review_lesson";
const INVALID_ARGUMENTS: &str = "Invalid arguments";
/// Python's `_GUARDRAIL_TASK_LIMIT`: the title filter runs over this first page only.
const GUARDRAIL_TASK_LIMIT: usize = 50;
const GUARDRAIL_PREFIX: &str = "Guardrail:";

pub fn retire_lesson_descriptor() -> MemoryToolDescriptor {
    MemoryToolDescriptor {
        name: RETIRE_LESSON,
        brief: "Retire an obsolete review lesson and report its open guardrail tasks.",
        description: "Retire an obsolete review lesson and report its open guardrail tasks.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "pattern_id": {"type": "string"},
                "evidence": {"type": "object"},
                "session_id": {"type": "string"},
            },
            "required": ["pattern_id", "evidence"],
        }),
    }
}

pub(crate) async fn retire_lesson(
    store: &MemoryStore,
    context: &ToolContext,
    arguments: &Value,
) -> Value {
    let scope = match ToolScope::of(context) {
        Ok(scope) => scope,
        Err(refusal) => return refusal,
    };
    match retire(store, &scope, arguments).await {
        Ok(body) => body,
        Err(Failure::Message(message)) => error(&message),
        Err(Failure::Store(fault)) => {
            tracing::error!(
                error_class = super::surface::class(&fault),
                "Review lesson retirement failed"
            );
            error("Internal server error")
        }
    }
}

/// The call's arguments, typed as the descriptor declares them.
struct Arguments<'a> {
    pattern_id: &'a str,
    evidence: &'a Map<String, Value>,
    session_id: Option<&'a str>,
}

impl<'a> Arguments<'a> {
    fn parse(arguments: &'a Value) -> Option<Self> {
        let fields = arguments.as_object()?;
        Some(Self {
            pattern_id: fields.get("pattern_id")?.as_str()?,
            evidence: fields.get("evidence")?.as_object()?,
            session_id: match fields.get("session_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.as_str()),
                Some(_) => return None,
            },
        })
    }
}

async fn retire(
    store: &MemoryStore,
    scope: &ToolScope,
    arguments: &Value,
) -> Result<Value, Failure> {
    let arguments =
        Arguments::parse(arguments).ok_or_else(|| Failure::Message(INVALID_ARGUMENTS.into()))?;
    // Python resolves the session before it checks the pattern and the evidence.
    calling_session(store, scope, arguments.session_id).await?;
    let pattern_id = py_strip(arguments.pattern_id);
    if pattern_id.is_empty() {
        return Err(Failure::Message(
            "retire_review_lesson requires a non-empty pattern_id".into(),
        ));
    }
    if arguments.evidence.is_empty() {
        return Err(Failure::Message(
            "retire_review_lesson requires non-empty evidence".into(),
        ));
    }
    let project = scope.project();
    let pattern_key = review_lesson::pattern_key(pattern_id);
    let pattern_tag = format!("pattern:{pattern_key}");
    let wanted = ["review-lesson", "confirmed", pattern_tag.as_str()];
    let (changed, guardrails) = store
        .change_all_guarded(
            &pattern_lock(project, &pattern_key),
            Reach::Owner(Some(project)),
            // Python's paged `alist_memories(project_only, "pattern", tags_all, active)`,
            // ordered as it orders them, read whole and row-locked: each retag is computed
            // from tags no other writer can change before it lands. The pattern tag is a
            // bound `text[]` element matched exactly by `?&`.
            async |tx| {
                let rows = tx
                    .query(
                        "SELECT id, COALESCE(tags, '[]'::jsonb)::text FROM memories
                         WHERE project_id = $1 AND is_global IS FALSE AND deleted_at IS NULL
                           AND memory_type = $2
                           AND COALESCE(tags, '[]'::jsonb) ?& $3::text[]
                         ORDER BY updated_at DESC, id FOR UPDATE",
                        &[&project, &MemoryType::Pattern.as_str(), &wanted.as_slice()],
                    )
                    .await?;
                rows.iter()
                    .map(|row| -> Result<(Uuid, Change), StoreError> {
                        let tags: Vec<String> = serde_json::from_str(row.try_get(1)?)?;
                        Ok((
                            row.try_get::<_, Uuid>(0)?,
                            Change::Update {
                                content: None,
                                tags: Some(stale_tags(&tags)),
                                memory_type: None,
                                rationale: None,
                            },
                        ))
                    })
                    .collect()
            },
            async || guardrail_refs(store, project, &pattern_tag).await,
        )
        .await?;
    let affected: Vec<Value> = changed
        .iter()
        .map(|changed| changed.record["id"].clone())
        .collect();
    Ok(json!({
        "success": true,
        "pattern_id": pattern_id,
        "affected_memory_ids": affected,
        "guardrail_task_refs": guardrails,
    }))
}

/// Python's `_replace_confirmed_with_stale` (class_recall.py:406-414).
fn stale_tags(tags: &[String]) -> Vec<String> {
    let mut retagged: Vec<String> = Vec::new();
    for tag in tags {
        let replacement = if tag == "confirmed" { "stale" } else { tag };
        if !retagged.iter().any(|kept| kept == replacement) {
            retagged.push(replacement.to_owned());
        }
    }
    if !retagged.iter().any(|kept| kept == "stale") {
        retagged.push("stale".to_owned());
    }
    retagged
}

/// The open tasks labelled with the pattern, as Python's `list_tasks` reads its first page,
/// whose titles start with `Guardrail:`.
async fn guardrail_refs(
    store: &MemoryStore,
    project: Uuid,
    label: &str,
) -> Result<Vec<Value>, StoreError> {
    let mut client = store.pool().get().await?;
    let project = project.to_string();
    let filters = ListFilters {
        project: Some(&project),
        closed: Some(false),
        label: Some(label),
        ..ListFilters::default()
    };
    let page = list_tasks_snapshot(&mut client, &filters, GUARDRAIL_TASK_LIMIT, 0).await?;
    Ok(page
        .rows
        .iter()
        .map(|(task, _)| task)
        .filter(|task| {
            task["title"]
                .as_str()
                .is_some_and(|title| title.starts_with(GUARDRAIL_PREFIX))
        })
        // The hydrated `ref` is Python's `_task_ref` (class_recall.py:417-421): `#seq`, else
        // the id's first 8 characters.
        .map(|task| task["ref"].clone())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::stale_tags;

    #[test]
    fn stale_tags_match_python() {
        let tags = |list: &[&str]| list.iter().map(|tag| (*tag).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            stale_tags(&tags(&["review-lesson", "confirmed", "pattern:k", "stale"])),
            tags(&["review-lesson", "stale", "pattern:k"])
        );
        assert_eq!(
            stale_tags(&tags(&["pattern:k", "review-lesson"])),
            tags(&["pattern:k", "review-lesson", "stale"])
        );
    }
}
