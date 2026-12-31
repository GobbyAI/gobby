//! Rule-driven memory surfacing: Python's `surface_memories` (memory_surface.py:107-176).
//!
//! Verified callers surface for an explicitly named session, using that session's stored project.
//! Managed agents can name sessions within their verified project.
//! A daemon-owned pipeline step can name only its run session within its run project.
//! Unresolvable sessions, refusals and faults return an empty index before any search or
//! surfaced statistic changes. A fault is logged by its class alone. Only a known trigger is
//! logged or echoed. Arguments outside the descriptor's types are refused.

use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use gobby_core::mcp::{ToolCaller, ToolContext};
use icu_casemap::CaseMapper;
use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{review_tools::error, scope::ToolScope};
use crate::{
    search::{Search, search_with_metadata},
    store::{MemoryStore, StoreError},
    write::policy::py_strip,
};

pub(crate) const SURFACE_MEMORIES: &str = "surface_memories";
/// memory_surface.py:25-27: the ranking cohort's floor on undecayed similarity.
const SURFACE_MIN_SCORE: f64 = 0.65;
/// memory_surface.py:28-29: five lines of unasked-for index.
const SURFACE_LIMIT: usize = 5;
/// memory_surface.py:30-32: the cap keeps a runaway payload out of the embedding request.
const MAX_QUERY_CHARS: usize = 2000;
/// memory_surface.py:33-35: shorter turn prompts skip the search.
const TURN_MIN_PROMPT_WORDS: usize = 6;
/// assistant_text.py:6-8: the last assistant message's kept tail, in code points.
const ASSISTANT_TAIL_CHARS: usize = 500;
/// push_exclusion.py: tags kept out of the pushed index.
const PUSH_EXCLUDED_TAGS: [&str; 1] = ["review-lesson"];
/// memory_surface.py:39-41: a recall this slow logs its stages at INFO.
const SLOW_RECALL: Duration = Duration::from_secs(1);

/// memory_surface.py:37: `SurfaceTrigger`.
const TRIGGERS: [&str; 4] = ["turn", "spawn_agent", "task", "handoff"];

type Stages = Vec<(&'static str, Duration)>;

pub(crate) async fn surface_memories(
    store: &MemoryStore,
    context: &ToolContext,
    arguments: &Value,
) -> Value {
    // Python's tool signature types all three as required strings and `trigger` as one of
    // four literals; the call is refused before any work, as its argument validation does.
    let (Some(text), Some(trigger), Some(session)) = (
        arguments["text"].as_str(),
        TRIGGERS
            .into_iter()
            .find(|known| arguments["trigger"].as_str() == Some(*known)),
        arguments["session_id"].as_str(),
    ) else {
        return error("Invalid arguments");
    };
    let started = Instant::now();
    let mut stages = Stages::new();
    let reply = match surface(store, context, text, trigger, session, &mut stages).await {
        Ok(Some(reply)) => reply,
        Ok(None) => empty(trigger),
        Err(class) => {
            tracing::warn!(
                trigger,
                error_class = class,
                "surface_memories failed, returning no memories"
            );
            empty(trigger)
        }
    };
    let total = started.elapsed();
    let rendered = stages
        .iter()
        .map(|(stage, took)| format!("{stage}={}ms", took.as_millis()))
        .collect::<Vec<_>>()
        .join(" ");
    if total >= SLOW_RECALL {
        tracing::info!(target: "gobby.memory", trigger, total_ms = total.as_millis(), stages = %rendered, "memory recall");
    } else {
        tracing::debug!(target: "gobby.memory", trigger, total_ms = total.as_millis(), stages = %rendered, "memory recall");
    }
    reply
}

fn empty(trigger: &str) -> Value {
    json!({"success": true, "trigger": trigger, "count": 0, "memories": []})
}

/// `Ok(None)` is the empty index; `Err` names the fault's class for the log.
async fn surface(
    store: &MemoryStore,
    context: &ToolContext,
    text: &str,
    trigger: &str,
    session: &str,
    stages: &mut Stages,
) -> Result<Option<Value>, &'static str> {
    let mut query: String = text.chars().take(MAX_QUERY_CHARS).collect();
    let words = py_split(text).count();
    if trigger == "turn" && 0 < words && words < TURN_MIN_PROMPT_WORDS {
        return Ok(None);
    }
    // A missing or non-substantive turn prompt searches the agent's own last message,
    // which needs the session row, so the blank-text exit waits for it.
    let fall_back = trigger == "turn" && !is_substantive_prompt(text);
    if !fall_back && py_strip(&query).is_empty() {
        return Ok(None);
    }
    let Ok(scope) = ToolScope::of_with_run(context) else {
        return Ok(None);
    };

    let resolving = Instant::now();
    let session = if scope.session_exact {
        Uuid::parse_str(session)
            .ok()
            .filter(|named| Some(*named) == scope.session_id)
    } else {
        let project = scope.current_project.map(|id| id.to_string());
        resolve_named_session(store, session, project.as_deref())
            .await
            .map_err(|fault| class(&fault))?
    };
    let Some(session) = session else {
        return Ok(None);
    };
    let row = session_row(store, session)
        .await
        .map_err(|fault| class(&fault))?;
    stages.push(("session_resolve", resolving.elapsed()));
    let Some((Some(project), last_assistant)) = row else {
        return Ok(None);
    };
    let project_bound =
        scope.session_exact || matches!(context.caller.as_ref(), Some(ToolCaller::Agent { .. }));
    if project_bound
        && scope
            .current_project
            .is_none_or(|id| id.to_string() != project)
    {
        return Ok(None);
    }

    if fall_back {
        query = last_assistant
            .map(|text| {
                let skip = text.chars().count().saturating_sub(ASSISTANT_TAIL_CHARS);
                text.chars().skip(skip).take(MAX_QUERY_CHARS).collect()
            })
            .unwrap_or_default();
        if py_strip(&query).is_empty() {
            return Ok(None);
        }
    }

    let searching = Instant::now();
    let excluded = PUSH_EXCLUDED_TAGS.map(str::to_owned);
    let memories = search_with_metadata(
        store,
        &Search {
            query: &query,
            embed_text: Some(&query),
            project_id: Some(&project),
            include_global: true,
            memory_type: None,
            limit: SURFACE_LIMIT,
            min_score: SURFACE_MIN_SCORE,
            tags_all: &[],
            tags_any: &[],
            tags_none: &excluded,
        },
    )
    .await
    .map_err(|fault| class(&fault))?;
    stages.push(("search", searching.elapsed()));

    let memories: Vec<Value> = memories
        .into_iter()
        .map(|row| {
            json!({
                "id": row["id"],
                "type": row["memory_type"],
                "search_via": row["search_via"],
                "updated_at": row["updated_at"],
                "content": row["content"],
                "rationale": row["rationale"],
            })
        })
        .collect();
    Ok(Some(json!({
        "success": true,
        "trigger": trigger,
        "count": memories.len(),
        "memories": memories,
        // The delivery formatter owns the re-show horizon but has no config access.
        "reshow_after_injections": store.settings().index_reshow_after_injections(),
    })))
}

async fn resolve_named_session(
    store: &MemoryStore,
    reference: &str,
    project: Option<&str>,
) -> Result<Option<Uuid>, StoreError> {
    let connection = store.pool().get().await?;
    Ok(
        gobby_core::session_ref::resolve(&connection, reference, project)
            .await?
            .and_then(|id| Uuid::parse_str(&id).ok()),
    )
}

/// The session row's non-empty project and its last assistant message.
async fn session_row(
    store: &MemoryStore,
    session: Uuid,
) -> Result<Option<(Option<String>, Option<String>)>, StoreError> {
    let connection = store.pool().get().await?;
    let Some(row) = connection
        .query_opt(
            "SELECT project_id::text, last_assistant_content FROM sessions WHERE id = $1",
            &[&session],
        )
        .await?
    else {
        return Ok(None);
    };
    let project: Option<String> = row.try_get(0)?;
    Ok(Some((
        project.filter(|project| !project.is_empty()),
        row.try_get(1)?,
    )))
}

/// The fault's class: never its message, which can carry memory content or connection text.
pub(crate) fn class(fault: &StoreError) -> &'static str {
    match fault {
        StoreError::Pool(_) => "Pool",
        StoreError::Postgres(_) => "Postgres",
        StoreError::Json(_) => "Json",
        StoreError::Timestamp(_) | StoreError::TimestampOutOfRange(_) => "Timestamp",
        StoreError::Embedding => "Embedding",
        StoreError::InvalidEmbeddingDimension => "InvalidEmbeddingDimension",
        StoreError::RestoreScope(_) => "RestoreScope",
        StoreError::Transaction(_) => "Transaction",
        StoreError::Generation(_) => "Generation",
        StoreError::Projection(_) => "Projection",
        StoreError::Variables(_) => "Variables",
        StoreError::NotFound => "NotFound",
        StoreError::Rejected(_) => "Rejected",
    }
}

/// Python's `str.split()`: Unicode whitespace plus the four ASCII separator controls.
fn py_split(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .filter(|word| !word.is_empty())
}

const SHORT_ACKNOWLEDGMENTS: [&str; 25] = [
    "ack",
    "approved",
    "awesome",
    "cool",
    "correct",
    "exactly",
    "fine",
    "good",
    "got it",
    "great",
    "k",
    "lgtm",
    "makes sense",
    "nice",
    "ok",
    "okay",
    "perfect",
    "right",
    "sounds good",
    "sure",
    "thanks",
    "thank you",
    "understood",
    "yes",
    "yep",
];
const CONTINUATIONS: [&str; 7] = [
    "carry on",
    "continue",
    "go ahead",
    "keep going",
    "please continue",
    "proceed",
    "resume",
];
const WAITS: [&str; 6] = ["hold", "hold on", "pause", "stop", "wait", "wait a moment"];
/// prompt_triage.py:70-72: past this many words a lifecycle verb opens a description of work.
const MAX_LIFECYCLE_COMMAND_WORDS: usize = 12;

/// prompt_triage.py:54-60, matched whole as `fullmatch` does.
static STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(?:^(?:any\s+)?(?:status(?:\s+update)?|progress|updates?)(?:\s+please)?\??$|",
        r"^(?:what(?:'s| is)|how(?:'s| is))\s+(?:the\s+)?(?:status|progress|it going)\??$|",
        r"^(?:are\s+you|is\s+it)\s+done\??$|^(?:done\s+yet|where\s+are\s+we|",
        r"how\s+far\s+along)\??$)$",
    ))
    .expect("status pattern")
});
/// prompt_triage.py:61-64.
static SKILL_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:please\s+)?(?:load|reload|use|install|uninstall|enable|disable)\b.*\bskill\b",
    )
    .expect("skill command pattern")
});
/// prompt_triage.py:65-69.
static LIFECYCLE_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^(?:please\s+)?(?:compact|handoff|resume|start|stop|end|close|pause)\b",
        r".*\b(?:agent|goal|session|task|turn)\b",
    ))
    .expect("lifecycle command pattern")
});

/// Python's `is_substantive_prompt` (prompt_triage.py:75-93): whether `text` states work a
/// memory search could inform.
fn is_substantive_prompt(text: &str) -> bool {
    let folded = CaseMapper::new().fold_string(text);
    let joined = py_split(&folded).collect::<Vec<_>>().join(" ");
    let normalized = joined.trim_matches(|c: char| " .!?,".contains(c));
    if normalized.is_empty()
        || SHORT_ACKNOWLEDGMENTS.contains(&normalized)
        || CONTINUATIONS.contains(&normalized)
        || WAITS.contains(&normalized)
        || STATUS.is_match(normalized)
        || normalized.starts_with('/')
        || SKILL_COMMAND.is_match(normalized)
    {
        return false;
    }
    !(py_split(normalized).count() <= MAX_LIFECYCLE_COMMAND_WORDS
        && LIFECYCLE_COMMAND.is_match(normalized))
}

#[cfg(test)]
mod tests {
    use super::is_substantive_prompt;

    #[test]
    fn prompt_triage_matches_python() {
        for prompt in [
            "",
            "  OK. ",
            "Got   it!",
            "please continue",
            "Wait a moment",
            "status update please?",
            "What's the status",
            "are you done?",
            "/compact",
            "Please enable the zzqv skill",
            "please close the task for this session",
        ] {
            assert!(!is_substantive_prompt(prompt), "{prompt:?}");
        }
        for prompt in [
            "Where is the lighthouse lamp kept",
            "start by reading the session store and then move the task claim path over please",
            "okay then",
        ] {
            assert!(is_substantive_prompt(prompt), "{prompt:?}");
        }
    }
}
