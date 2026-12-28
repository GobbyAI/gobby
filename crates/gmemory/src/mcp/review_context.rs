//! Dormant recall of project memories and review lessons relevant to review findings.
//!
//! Each finding becomes one search query, plus its first 240 code points when it is
//! longer. Every query runs two keyword-or-hybrid searches as Python's review learning
//! does: project and global memories that are not lessons, then the project's lessons
//! outside the plan domain. The searches record no access, as Python's caller is not a
//! surfaced one.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use tokio_postgres::types::ToSql;

use super::{
    descriptors::MemoryToolDescriptor,
    review_files::truthy,
    review_tools::{error, python_space, slug},
};
use crate::{
    graph::prompts::python_repr,
    search::{Search, search_candidates},
    store::{self, MemoryStore},
};

pub(crate) const RECALL_CONTEXT: &str = "recall_review_context";

const MAX_FINDINGS: usize = 20;
const MATCHES_PER_FINDING: usize = 5;
const MAX_FLAT_MATCHES: usize = 100;
const SEARCH_LIMIT: usize = 5;
const SECOND_QUERY_CHARS: usize = 240;
const SNIPPET_CHARS: usize = 240;
const SLUG_CHARS: usize = 48;
const QUERY_FIELDS: [&str; 6] = [
    "title",
    "message",
    "suggestion",
    "path",
    "symbol",
    "rule_id",
];
const LESSON: &str = "review-lesson";
const PLAN_DOMAIN: &str = "lesson-domain:plan";

pub fn recall_context_descriptor() -> MemoryToolDescriptor {
    let text = |description: &str| json!({"type": "string", "description": description});
    MemoryToolDescriptor {
        name: RECALL_CONTEXT,
        brief: "Recall project memories and review lessons relevant to review findings.",
        description: "Recall project memories and review lessons relevant to review findings.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "findings": {
                    "type": "array",
                    "description": "Up to 20 review findings as structured objects or plain text. Each finding returns at most 5 matches.",
                    "maxItems": 20,
                    "items": {"oneOf": [
                        {
                            "type": "object",
                            "description": "Structured review finding.",
                            "additionalProperties": true,
                            "properties": {
                                "title": text("Short finding title."),
                                "message": text("Finding message or diagnostic text."),
                                "suggestion": text("Reviewer-suggested change."),
                                "path": text("Repository path the finding applies to."),
                                "symbol": text("Code symbol the finding applies to."),
                                "rule_id": text("Reviewer or analyzer rule identifier."),
                                "query_hints": {
                                    "description": "Additional recall search terms.",
                                    "oneOf": [
                                        {"type": "array", "items": {"type": "string"}},
                                        {"type": "string"}
                                    ]
                                }
                            }
                        },
                        text("Plain finding message.")
                    ]}
                },
                "proposed_changes": {
                    "type": "object",
                    "description": "Optional proposed change context for recall search."
                },
                "source": text("Review source identifier."),
                "source_kind": text("Kind of review signal."),
                "session_id": text("Interactive session; defaults to the ambient caller session."),
                "repo": text("Repository identifier; also ranks lessons tagged for this repository first."),
                "language": text("Programming language context; also ranks lessons tagged for this language first.")
            },
            "required": ["findings"]
        }),
    }
}

/// Answers the tool for the caller's project. Every storage fault answers the fixed
/// internal error; Python instead fails one finding open for some error classes.
pub(crate) async fn recall_context(
    store: &MemoryStore,
    project_id: &str,
    arguments: &Value,
) -> Value {
    let Some(findings) = arguments
        .as_object()
        .and_then(|fields| fields.get("findings"))
    else {
        return error("Invalid arguments");
    };
    let findings = match normalized_findings(findings) {
        Ok(findings) => findings,
        Err(refusal) => return error(&refusal),
    };
    match recall(store, project_id, arguments, &findings).await {
        Ok((grouped, flat)) => json!({"success": true, "findings": grouped, "matches": flat}),
        Err(failure) => {
            tracing::warn!(
                error_class = super::surface::class(&failure),
                "Review-learning context recall failed"
            );
            error("Internal server error")
        }
    }
}

fn normalized_findings(findings: &Value) -> Result<Vec<Map<String, Value>>, String> {
    let Value::Array(findings) = findings else {
        return Err("findings must be an array".to_owned());
    };
    findings
        .iter()
        .take(MAX_FINDINGS)
        .enumerate()
        .map(|(index, finding)| match finding {
            Value::Object(fields) => Ok(fields.clone()),
            Value::String(message) => Ok(Map::from_iter([(
                "message".to_owned(),
                Value::String(message.clone()),
            )])),
            _ => Err(format!("findings[{index}] must be an object or string")),
        })
        .collect()
}

async fn recall(
    store: &MemoryStore,
    project_id: &str,
    arguments: &Value,
    findings: &[Map<String, Value>],
) -> store::Result<(Vec<Value>, Vec<Value>)> {
    let wanted = wanted_tags(store, arguments).await?;
    let mut grouped = Vec::with_capacity(findings.len());
    let mut flat: Vec<Value> = Vec::new();
    for (index, finding) in findings.iter().enumerate() {
        let mut matches = Vec::new();
        let mut seen = HashSet::new();
        for query in queries(finding, arguments) {
            for lessons in [false, true] {
                let tags_all = if lessons {
                    vec![LESSON.to_owned()]
                } else {
                    Vec::new()
                };
                let tags_none = vec![if lessons { PLAN_DOMAIN } else { LESSON }.to_owned()];
                let request = Search {
                    query: &query,
                    embed_text: None,
                    project_id: Some(project_id),
                    include_global: !lessons,
                    memory_type: None,
                    limit: SEARCH_LIMIT,
                    min_score: 0.0,
                    tags_all: &tags_all,
                    tags_any: &[],
                    tags_none: &tags_none,
                };
                for row in search_candidates(store, &request).await? {
                    let id = row["id"].as_str().unwrap_or_default().to_owned();
                    if seen.insert(id.clone()) {
                        matches.push(recall_match(index, id, &row));
                    }
                }
            }
        }
        let ranked = ranked(matches, &wanted);
        let room = MAX_FLAT_MATCHES.saturating_sub(flat.len());
        flat.extend(ranked.iter().take(room).cloned());
        grouped.push(json!({"finding_index": index, "matches": ranked}));
    }
    Ok((grouped, flat))
}

fn recall_match(index: usize, id: String, row: &Value) -> Value {
    let tags = row["tags"].as_array().cloned().unwrap_or_default();
    let lesson = tags.iter().any(|tag| tag.as_str() == Some(LESSON));
    json!({
        "finding_index": index,
        "memory_id": id,
        "content_snippet": snippet(row["content"].as_str().unwrap_or_default()),
        "tags": tags,
        "reason": if lesson { "matched review lesson" } else { "matched project memory" },
    })
}

/// Lessons tagged for the language or repo first, other lessons next, project
/// memories last, keeping search order within each tier.
fn ranked(mut matches: Vec<Value>, wanted: &[String]) -> Vec<Value> {
    let tier = |found: &Value| {
        let tags: Vec<&str> = found["tags"]
            .as_array()
            .map(|tags| tags.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !tags.contains(&LESSON) {
            2
        } else if wanted.iter().any(|tag| tags.contains(&tag.as_str())) {
            0
        } else {
            1
        }
    };
    matches.sort_by_key(tier);
    matches.truncate(MATCHES_PER_FINDING);
    matches
}

/// Python's `str()` of a JSON value.
pub(super) fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => python_repr(other),
    }
}

/// Python's `_flatten` of call-level context.
fn flatten(value: &Value) -> String {
    match value {
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| format!("{key} {}", python_str(value)))
            .collect::<Vec<_>>()
            .join(" "),
        Value::Array(items) => items.iter().map(python_str).collect::<Vec<_>>().join(" "),
        other => python_str(other),
    }
}

/// Python's `str.strip()` then `re.sub(r"\s+", " ", ...)`.
fn compact(text: &str) -> String {
    let mut compact = String::with_capacity(text.len());
    let mut space = false;
    for character in text.trim_matches(python_space).chars() {
        if python_space(character) {
            space = true;
            continue;
        }
        if space {
            compact.push(' ');
            space = false;
        }
        compact.push(character);
    }
    compact
}

fn queries(finding: &Map<String, Value>, arguments: &Value) -> Vec<String> {
    let mut terms: Vec<String> = QUERY_FIELDS
        .iter()
        .filter_map(|key| finding.get(*key).filter(|value| truthy(value)))
        .map(python_str)
        .collect();
    match finding.get("query_hints") {
        Some(Value::Array(hints)) => {
            terms.extend(hints.iter().filter(|hint| truthy(hint)).map(python_str));
        }
        Some(hints) if truthy(hints) => terms.push(python_str(hints)),
        _ => {}
    }
    for key in [
        "proposed_changes",
        "source",
        "source_kind",
        "repo",
        "language",
    ] {
        if let Some(value) = arguments.get(key).filter(|value| truthy(value)) {
            terms.push(flatten(value));
        }
    }
    let combined = terms
        .into_iter()
        .filter(|term| !term.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let combined = combined.trim_matches(python_space);
    if combined.is_empty() {
        return vec![python_repr(&Value::Object(finding.clone()))];
    }
    // Stripped text has no edge whitespace, so this is Python's `re.sub` alone.
    let query = compact(combined);
    let mut queries = vec![query.clone()];
    if query.chars().count() > SECOND_QUERY_CHARS {
        queries.push(query.chars().take(SECOND_QUERY_CHARS).collect());
    }
    queries
}

fn snippet(content: &str) -> String {
    let compact = compact(content);
    if compact.chars().count() <= SNIPPET_CHARS {
        return compact;
    }
    let mut cut: String = compact.chars().take(SNIPPET_CHARS - 3).collect();
    cut.push_str("...");
    cut
}

/// The `lang:` and `repo:` tags Python's `slugify` builds for the call's context. A
/// slug that is hashed ends in the first 12 hex digits of the SHA-256 of `str(value)`.
async fn wanted_tags(store: &MemoryStore, arguments: &Value) -> store::Result<Vec<String>> {
    let mut wanted = Vec::new();
    for (key, prefix, hashed) in [("language", "lang", false), ("repo", "repo", true)] {
        let Some(value) = arguments.get(key).filter(|value| truthy(value)) else {
            continue;
        };
        let text = python_str(value);
        let slug = slug(&text);
        let slug = if hashed || slug.chars().count() > SLUG_CHARS {
            let prefix: String = slug.chars().take(SLUG_CHARS - 13).collect();
            let prefix = match prefix.trim_matches('-') {
                "" => "value",
                kept => kept,
            };
            let bounded: String = format!("{prefix}-{}", short_hash(store, &text).await?)
                .chars()
                .take(SLUG_CHARS)
                .collect();
            bounded.trim_matches('-').to_owned()
        } else {
            slug
        };
        wanted.push(format!("{prefix}:{slug}"));
    }
    Ok(wanted)
}

async fn short_hash(store: &MemoryStore, text: &str) -> store::Result<String> {
    let connection = store.pool().get().await?;
    let original = text.as_bytes();
    let parameters: [&(dyn ToSql + Sync); 1] = [&original];
    let row = connection
        .query_one(
            "SELECT left(encode(sha256($1::bytea), 'hex'), 12)",
            &parameters,
        )
        .await?;
    Ok(row.try_get(0)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{compact, normalized_findings, queries, snippet};

    #[test]
    fn queries_follow_python_term_order_and_cut() {
        let finding = json!({"message": "m", "title": "t", "query_hints": ["h", 0]});
        let finding = finding.as_object().expect("finding object");
        assert_eq!(
            queries(
                finding,
                &json!({"language": "L", "source": {"a": [1, None::<u8>]}})
            ),
            vec!["t m h a [1, None] L".to_owned()]
        );
        let long = format!("\u{2003}\u{1F600}\u{1c} {} xyz", "q".repeat(240));
        let finding = json!({"message": long});
        let cut = queries(finding.as_object().expect("finding object"), &json!({}));
        assert_eq!(cut.len(), 2);
        assert_eq!(cut[1].chars().count(), 240);
        assert!(cut[1].starts_with("\u{1F600} q"));
    }

    #[test]
    fn empty_terms_fall_back_to_the_python_repr() {
        let finding = json!({"message": " \u{1c} ", "z": "\u{1c}"});
        assert_eq!(
            queries(finding.as_object().expect("finding object"), &json!({})),
            vec!["{'message': ' \\x1c ', 'z': '\\x1c'}".to_owned()]
        );
    }

    /// Python's recording kept every query its search received, in call order: two
    /// searches per query, none for a refused call.
    #[test]
    fn queries_match_the_recorded_python_searches() {
        let oracle: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/mem4/recall_review_context.json"
        ))
        .expect("recorded context oracle");
        let mut built = Vec::new();
        for case in oracle["cases"].as_array().expect("recorded cases") {
            let arguments = &case["arguments"];
            let Ok(findings) = normalized_findings(&arguments["findings"]) else {
                continue;
            };
            for finding in &findings {
                for query in queries(finding, arguments) {
                    built.extend([query.clone(), query]);
                }
            }
        }
        let recorded: Vec<&str> = oracle["searches"]
            .as_array()
            .expect("recorded searches")
            .iter()
            .filter_map(|search| search["query"].as_str())
            .collect();
        assert_eq!(built, recorded);
    }

    #[test]
    fn snippets_cut_at_237_code_points() {
        assert_eq!(compact("\u{2003} a \u{1c}\n b "), "a b");
        assert_eq!(snippet(&"s".repeat(240)), "s".repeat(240));
        assert_eq!(snippet(&"s".repeat(241)), format!("{}...", "s".repeat(237)));
    }
}
