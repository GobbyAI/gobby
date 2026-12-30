//! Dormant reads for the review-learning tool server.

use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap},
};

use futures_util::{TryStreamExt, pin_mut};
use gobby_core::session_ref::py_int;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::types::ToSql;

use super::descriptors::MemoryToolDescriptor;
use crate::{
    graph::prompts::python_repr,
    model::normalize_timestamps,
    store::{self, MemoryStore, RECORD},
};

pub(crate) const LIST_CHECK_KEYS: &str = "list_check_keys";
pub(crate) const RECALL_BY_CLASS: &str = "recall_review_lessons_by_class";

/// Each review source with the lesson domain it belongs to.
const SOURCE_KINDS: [(&str, &str); 8] = [
    ("review_comment", "code"),
    ("ci_check", "code"),
    ("agent_review", "code"),
    ("qa_rejection", "code"),
    ("static_analysis", "code"),
    ("test_failure", "code"),
    ("plan_review", "plan"),
    ("task_validation", "code"),
];

/// SQL for Python's bounded slug. A slug past its limit ends in a hash of the
/// original UTF-8 value.
const BOUNDED_SLUG: &str = "CASE WHEN length(normalized) > max_length THEN
        COALESCE(NULLIF(btrim(left(normalized, max_length - 13), '-'), ''), 'value')
            || '-' || left(encode(sha256(original), 'hex'), 12)
        ELSE normalized END";

/// Public metadata for the review-learning read-only check-key enumeration.
pub fn list_check_keys_descriptor() -> MemoryToolDescriptor {
    MemoryToolDescriptor {
        name: LIST_CHECK_KEYS,
        brief: "List all check-key identities recorded for a review-lesson class. Requires: lesson_domain, lesson_type",
        description: "List all check-key identities recorded for a review-lesson class.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "lesson_domain": {"type": "string"},
                "lesson_type": {"type": "string"},
                "category": {"type": "string"}
            },
            "required": ["lesson_domain", "lesson_type"]
        }),
    }
}

#[derive(Deserialize)]
struct CheckKeyRequest {
    lesson_domain: String,
    lesson_type: String,
    category: Option<String>,
}

pub(crate) async fn list_check_keys(
    store: &MemoryStore,
    project_id: &str,
    arguments: Value,
) -> Value {
    let Ok(request) = serde_json::from_value::<CheckKeyRequest>(arguments) else {
        return error("Invalid arguments");
    };
    if !matches!(request.lesson_domain.as_str(), "code" | "plan") {
        return error("lesson_domain must be one of: code, plan");
    }
    if request.lesson_type.trim_matches(python_space).is_empty() {
        return error("lesson_types must contain non-empty strings");
    }
    if request
        .category
        .as_deref()
        .is_some_and(|category| category.trim_matches(python_space).is_empty())
    {
        return error("category must be a non-empty string");
    }

    match check_keys(store, project_id, &request).await {
        Ok(keys) => json!({"success": true, "count": keys.len(), "check_keys": keys}),
        Err(failure) => {
            tracing::warn!(
                error_class = super::surface::class(&failure),
                "Review-learning check-key read failed"
            );
            error("Internal server error")
        }
    }
}

pub(super) fn error(message: &str) -> Value {
    json!({"success": false, "error": message})
}

pub(super) fn python_space(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}

pub(super) fn slug(value: &str) -> String {
    let slug = value
        .to_lowercase()
        .split(|character: char| !character.is_ascii_lowercase() && !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        "unknown".to_owned()
    } else {
        slug
    }
}

async fn check_keys(
    store: &MemoryStore,
    project_id: &str,
    request: &CheckKeyRequest,
) -> store::Result<BTreeSet<String>> {
    let lesson_slug = slug(&request.lesson_type);
    let category_slug = request.category.as_deref().map(slug);
    let lesson_bytes = request.lesson_type.as_bytes();
    let category_bytes = request.category.as_deref().map(str::as_bytes);
    // Stream one project-only snapshot.
    let sql = format!(
        "WITH class_tags AS (
            SELECT array_agg(prefix || {BOUNDED_SLUG}) AS tags
            FROM (VALUES
                ('lesson-type:', $3::bytea, $4::text, 40),
                ('category:', $5::bytea, $6::text, 48)
            ) AS requested(prefix, original, normalized, max_length)
            WHERE normalized IS NOT NULL
        )
        SELECT {RECORD}::text AS record
        FROM memories AS m CROSS JOIN class_tags
        WHERE m.project_id = $1::text::uuid AND m.is_global IS FALSE
          AND m.deleted_at IS NULL AND m.memory_type = 'pattern'
          AND m.tags ?& (class_tags.tags || ARRAY['review-lesson', 'confirmed', $2::text])"
    );
    let domain_tag = format!("lesson-domain:{}", request.lesson_domain);
    let parameters: [&(dyn ToSql + Sync); 6] = [
        &project_id,
        &domain_tag,
        &lesson_bytes,
        &lesson_slug,
        &category_bytes,
        &category_slug,
    ];
    let connection = store.pool().get().await?;
    let rows = connection.query_raw(sql.as_str(), parameters).await?;
    pin_mut!(rows);
    let mut keys = BTreeSet::new();
    while let Some(row) = rows.try_next().await? {
        let mut record: Value = serde_json::from_str(row.try_get("record")?)?;
        normalize_timestamps(&mut record)?;
        let key = record["tags"].as_array().and_then(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .find_map(|tag| tag.strip_prefix("check-key:"))
        });
        if let Some(key) = key.filter(|key| !key.is_empty()) {
            keys.insert(key.to_owned());
        }
    }
    Ok(keys)
}

/// Public metadata for the read-only lesson recall by class.
pub fn recall_by_class_descriptor() -> MemoryToolDescriptor {
    MemoryToolDescriptor {
        name: RECALL_BY_CLASS,
        brief: "Recall confirmed review lessons for a domain-qualified lesson class. Requires: lesson_domain, lesson_types",
        description: "Recall confirmed review lessons for a domain-qualified lesson class.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "lesson_domain": {"type": "string"},
                "lesson_types": {"type": "array"},
                "source_kinds": {"type": "array"},
                "limit": {"type": "integer", "default": 3}
            },
            "required": ["lesson_domain", "lesson_types"]
        }),
    }
}

struct ClassRequest<'a> {
    domain: &'a str,
    lesson_types: Vec<&'a str>,
    source_kinds: Option<Vec<&'a str>>,
    limit: usize,
}

impl<'a> ClassRequest<'a> {
    /// Check the arguments in Python's order, with Python's refusal texts.
    fn parse(arguments: &'a Value) -> Result<Self, String> {
        let (Some(domain), Some(lesson_types)) = (
            arguments.get("lesson_domain"),
            arguments.get("lesson_types"),
        ) else {
            return Err("Invalid arguments".to_owned());
        };
        let domain = domain
            .as_str()
            .filter(|domain| matches!(*domain, "code" | "plan"))
            .ok_or("lesson_domain must be one of: code, plan")?;
        let lesson_types = lesson_types
            .as_array()
            .filter(|types| !types.is_empty())
            .ok_or("lesson_types must contain at least one lesson type")?
            .iter()
            .map(|lesson_type| {
                lesson_type
                    .as_str()
                    .filter(|text| !text.trim_matches(python_space).is_empty())
            })
            .collect::<Option<_>>()
            .ok_or("lesson_types must contain non-empty strings")?;
        let source_kinds = match arguments.get("source_kinds") {
            None | Some(Value::Null) => None,
            Some(Value::Array(kinds)) => Some(
                kinds
                    .iter()
                    .map(|kind| source_kind(kind, domain))
                    .collect::<Result<_, _>>()?,
            ),
            Some(_) => return Err("source_kinds must be a list".to_owned()),
        };
        let limit = match arguments.get("limit") {
            None => 3,
            Some(limit) => {
                bounded_limit(limit, 5).ok_or("limit must be a numeric value between 1 and 5")?
            }
        };
        Ok(Self {
            domain,
            lesson_types,
            source_kinds,
            limit,
        })
    }
}

fn source_kind<'a>(kind: &'a Value, domain: &str) -> Result<&'a str, String> {
    let known = kind
        .as_str()
        .and_then(|name| SOURCE_KINDS.iter().find(|(known, _)| *known == name));
    let Some((name, owner)) = known else {
        return Err(format!("unknown source kind: {}", python_repr(kind)));
    };
    if *owner != domain {
        return Err(format!(
            "source kind '{name}' does not belong to lesson_domain '{domain}'"
        ));
    }
    Ok(name)
}

/// Python's `int(limit)` held between 1 and `upper`.
pub(super) fn bounded_limit(limit: &Value, upper: usize) -> Option<usize> {
    match limit {
        // Python reads `True` as 1 and `False` as 0, so both land on the lower bound.
        Value::Bool(_) => Some(1),
        // The cast drops the fraction, as Python's `int` does.
        Value::Number(number) => Some(number.as_f64()?.clamp(1.0, upper as f64) as usize),
        Value::String(text) => {
            let text = text.trim_matches(python_space);
            let (negative, digits) = match text.strip_prefix('-') {
                Some(digits) => (true, digits),
                None => (false, text.strip_prefix('+').unwrap_or(text)),
            };
            // Python allows one underscore between two digits.
            if digits.split('_').any(str::is_empty) {
                return None;
            }
            let digits = py_int(&digits.replace('_', "")).ok()?;
            Some(match digits.parse::<usize>() {
                _ if negative => 1,
                Ok(value) => value.clamp(1, upper),
                // Only a number too large for usize fails here.
                Err(_) => upper,
            })
        }
        _ => None,
    }
}

pub(crate) async fn recall_by_class(
    store: &MemoryStore,
    project_id: &str,
    arguments: &Value,
) -> Value {
    let request = match ClassRequest::parse(arguments) {
        Ok(request) => request,
        Err(refusal) => return error(&refusal),
    };
    match class_patterns(store, project_id, &request).await {
        Ok(patterns) => {
            let lessons: Vec<Lesson> = patterns
                .iter()
                .filter_map(Lesson::build)
                .take(request.limit)
                .collect();
            json!({
                "success": true,
                "count": lessons.len(),
                "lessons": lessons.iter().map(Lesson::to_json).collect::<Vec<_>>(),
                "message": guidance(
                    lessons
                        .iter()
                        .map(|lesson| ("matched lesson class", &lesson.advice))
                ),
            })
        }
        Err(failure) => {
            tracing::warn!(
                error_class = super::surface::class(&failure),
                "Review-learning class recall failed"
            );
            error("Internal server error")
        }
    }
}

/// The memories of one pattern: its newest record and every distinct occurrence.
struct Pattern {
    newest: Value,
    occurrences: BTreeSet<String>,
}

/// Read every confirmed lesson of the class, grouped by pattern. Patterns with
/// more occurrences come first, then the newer, then the lower memory id.
async fn class_patterns(
    store: &MemoryStore,
    project_id: &str,
    request: &ClassRequest<'_>,
) -> store::Result<Vec<Pattern>> {
    let sql = format!(
        "WITH class_tags AS (
            SELECT array_agg('lesson-type:' || {BOUNDED_SLUG}) AS tags
            FROM (SELECT original, normalized, 40 AS max_length
                FROM unnest($3::bytea[], $4::text[]) AS given(original, normalized)) AS requested
        )
        SELECT {RECORD}::text AS record
        FROM memories AS m CROSS JOIN class_tags
        WHERE m.project_id = $1::text::uuid AND m.is_global IS FALSE
          AND m.deleted_at IS NULL AND m.memory_type = 'pattern'
          AND m.tags ?& ARRAY['review-lesson', 'confirmed', $2::text]
          AND m.tags ?| class_tags.tags
          AND ($5::text[] IS NULL OR m.tags ?| $5::text[])
        ORDER BY m.created_at DESC, m.id"
    );
    let domain_tag = format!("lesson-domain:{}", request.domain);
    let originals: Vec<&[u8]> = request
        .lesson_types
        .iter()
        .map(|text| text.as_bytes())
        .collect();
    let slugs: Vec<String> = request.lesson_types.iter().map(|text| slug(text)).collect();
    let source_tags: Option<Vec<String>> = request.source_kinds.as_ref().map(|kinds| {
        kinds
            .iter()
            .map(|kind| format!("source-kind:{kind}"))
            .collect()
    });
    let parameters: [&(dyn ToSql + Sync); 5] =
        [&project_id, &domain_tag, &originals, &slugs, &source_tags];
    let connection = store.pool().get().await?;
    let rows = connection.query_raw(sql.as_str(), parameters).await?;
    pin_mut!(rows);

    // Rows arrive newest first, so the first record of a pattern is its newest.
    let mut patterns: Vec<Pattern> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    while let Some(row) = rows.try_next().await? {
        let mut record: Value = serde_json::from_str(row.try_get("record")?)?;
        normalize_timestamps(&mut record)?;
        let occurrences: Vec<String> = tags(&record)
            .filter(|tag| tag.starts_with("occurrence:"))
            .map(str::to_owned)
            .collect();
        let key = [
            tag_value(&record, "pattern:"),
            &Fields::of(&record).pattern_id,
            text(&record, "id"),
        ]
        .into_iter()
        .find(|key| !key.is_empty())
        .unwrap_or_default()
        .to_owned();
        let position = *positions.entry(key).or_insert_with(|| {
            patterns.push(Pattern {
                newest: record,
                occurrences: BTreeSet::new(),
            });
            patterns.len() - 1
        });
        patterns[position].occurrences.extend(occurrences);
    }
    patterns.sort_by_key(|pattern| Reverse(pattern.occurrences.len()));
    Ok(patterns)
}

pub(super) fn text<'a>(record: &'a Value, field: &str) -> &'a str {
    record[field].as_str().unwrap_or_default()
}

fn tags(record: &Value) -> impl Iterator<Item = &str> {
    record["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

pub(super) fn tag_value<'a>(record: &'a Value, prefix: &str) -> &'a str {
    tags(record)
        .find_map(|tag| tag.strip_prefix(prefix))
        .unwrap_or_default()
}

/// The `- key: value` lines a lesson's content carries. The last line of a key wins.
#[derive(Default)]
struct Fields {
    pattern_id: String,
    principle: String,
    prevention: String,
}

impl Fields {
    fn of(record: &Value) -> Self {
        let mut fields = Self::default();
        for line in text(record, "content").split(python_line_break) {
            let Some((key, value)) = line
                .trim_matches(python_space)
                .strip_prefix("- ")
                .and_then(|line| line.split_once(':'))
            else {
                continue;
            };
            let field = match key {
                "pattern_id" => &mut fields.pattern_id,
                "principle" => &mut fields.principle,
                "prevention" => &mut fields.prevention,
                _ => continue,
            };
            value.trim_matches(python_space).clone_into(field);
        }
        fields
    }
}

/// A boundary of Python's `str.splitlines`.
pub(super) fn python_line_break(character: char) -> bool {
    matches!(
        character,
        '\n'..='\r' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// The guidance one lesson memory carries.
pub(super) struct Advice {
    pub(super) pattern_id: String,
    pub(super) principle: String,
    pub(super) prevention: String,
    pub(super) do_text: String,
    pub(super) avoid: String,
}

impl Advice {
    /// `None` when the memory carries no guidance to act on. The fields are stripped.
    pub(super) fn new(pattern_id: String, principle: String, prevention: String) -> Option<Self> {
        if principle.is_empty() && prevention.is_empty() {
            return None;
        }
        let (mut do_text, avoid) = split_prevention(&prevention);
        if do_text.is_empty() && avoid.is_empty() {
            let fallback = if prevention.is_empty() {
                &principle
            } else {
                &prevention
            };
            do_text.clone_from(fallback);
        }
        Some(Self {
            pattern_id,
            principle,
            prevention,
            do_text,
            avoid,
        })
    }
}

/// One pattern's guidance, read from its newest memory.
struct Lesson<'a> {
    pattern: &'a Pattern,
    advice: Advice,
}

impl<'a> Lesson<'a> {
    fn build(pattern: &'a Pattern) -> Option<Self> {
        let Fields {
            mut pattern_id,
            principle,
            prevention,
        } = Fields::of(&pattern.newest);
        if pattern_id.is_empty() {
            tag_value(&pattern.newest, "pattern:").clone_into(&mut pattern_id);
        }
        let advice = Advice::new(pattern_id, principle, prevention)?;
        Some(Self { pattern, advice })
    }

    fn to_json(&self) -> Value {
        let newest = &self.pattern.newest;
        let advice = &self.advice;
        json!({
            "memory_id": text(newest, "id"),
            "pattern_id": advice.pattern_id,
            "lesson_domain": tag_value(newest, "lesson-domain:"),
            "lesson_type": tag_value(newest, "lesson-type:"),
            "source_kind": tag_value(newest, "source-kind:"),
            "category": tag_value(newest, "category:"),
            "check_key": tag_value(newest, "check-key:"),
            "occurrence_count": self.pattern.occurrences.len(),
            "principle": advice.principle,
            "prevention": advice.prevention,
            "do": advice.do_text,
            "avoid": advice.avoid,
        })
    }
}

/// Split a prevention text into what to do and what to avoid.
fn split_prevention(prevention: &str) -> (String, String) {
    const AVOID: &str = "avoid ";
    let lower = prevention.to_lowercase();
    // Python finds the marker in the lowercase text and cuts the original at that
    // character count, although lowercasing can change the length.
    let characters_before = |at: usize| lower[..at].chars().count();
    let trim = |text: String| text.trim_matches([' ', ';', '.']).to_owned();
    let do_text = if lower.starts_with(AVOID) {
        String::new()
    } else if let Some(at) = lower.find("; avoid ") {
        trim(prevention.chars().take(characters_before(at)).collect())
    } else {
        prevention.to_owned()
    };
    let avoid = lower.find(AVOID).map_or_else(String::new, |at| {
        let start = characters_before(at) + AVOID.len();
        trim(prevention.chars().skip(start).collect())
    });
    (do_text, avoid)
}

/// The advisory text for the recalled lessons, each under its label.
pub(super) fn guidance<'a>(lessons: impl IntoIterator<Item = (&'a str, &'a Advice)>) -> String {
    let mut lines = vec!["<review-guidance>".to_owned()];
    for (label, advice) in lessons {
        let pattern_id = match advice.pattern_id.as_str() {
            "" => "review-lesson",
            pattern_id => pattern_id,
        };
        lines.push(format!("- {label} [{pattern_id}]"));
        if !advice.do_text.is_empty() {
            lines.push(format!("  Do: {}", one_line(&advice.do_text)));
        }
        if !advice.avoid.is_empty() {
            lines.push(format!("  Avoid: {}", one_line(&advice.avoid)));
        }
        if !advice.principle.is_empty() && advice.principle != advice.do_text {
            lines.push(format!("  Principle: {}", one_line(&advice.principle)));
        }
    }
    if lines.len() == 1 {
        return String::new();
    }
    lines.push("</review-guidance>".to_owned());
    lines.join("\n")
}

fn one_line(text: &str) -> String {
    let words: Vec<&str> = text
        .split(python_space)
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ").trim_end_matches('.').to_owned()
}
