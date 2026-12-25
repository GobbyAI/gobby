//! A review lesson's identity, tags and content, as Python's `review_learning.lessons` and
//! `review_learning.fingerprint` derive them. Everything here is pure: path work and storage
//! stay with the record tool.

use gobby_core::json::{Json, Style, dumps};
use serde_json::{Map, Value, json};

use super::{
    review_context::python_str,
    review_files::truthy,
    review_tools::{python_space, slug},
};
use crate::graph::prompts::python_repr;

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
const CI_SOURCE_KINDS: [&str; 3] = ["ci_check", "static_analysis", "test_failure"];
const DECISIONS: [&str; 4] = ["confirmed", "no-fix-policy", "stale", "invalid"];
const RISKS: [&str; 3] = ["low", "medium", "high"];
const GUARDRAIL_TARGETS: [&str; 8] = [
    "helper",
    "test",
    "checklist",
    "rule",
    "workflow",
    "pipeline",
    "validation",
    "tool-config",
];
const VERIFIED_FIX_KEYS: [&str; 7] = [
    "verified_fix",
    "verified_fix_ref",
    "confirmed_fix",
    "fix_ref",
    "commit",
    "commit_sha",
    "changes_id",
];
/// `json.dumps(value, sort_keys=True, default=str)`.
const BLOB: Style = Style {
    ensure_ascii: true,
    compact: false,
    sort_keys: true,
    allow_nan: true,
};

/// The lesson domain of a valid source kind, or Python's refusal.
pub(super) fn source_kind_domain(kind: &str) -> Result<&'static str, String> {
    SOURCE_KINDS
        .iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, domain)| *domain)
        .ok_or_else(|| format!("Invalid source_kind: {kind}"))
}

pub(super) fn validate_decision(decision: &str) -> Result<(), String> {
    member(decision, &DECISIONS, "decision")
}

pub(super) fn is_ci(kind: &str) -> bool {
    CI_SOURCE_KINDS.contains(&kind)
}

fn member(value: &str, allowed: &[&str], label: &str) -> Result<(), String> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(format!("Invalid {label}: {value}"))
    }
}

/// Python's `_validate_recorded_finding`.
pub(super) fn validate_finding(finding: &Map<String, Value>) -> Result<(), String> {
    let filled = |fields: [&str; 2]| {
        fields
            .iter()
            .any(|field| !clean_or(finding.get(*field)).is_empty())
    };
    let mut missing = Vec::new();
    if !filled(["title", "message"]) {
        missing.push("title or message");
    }
    if !filled(["principle", "prevention"]) {
        missing.push("principle or prevention");
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "finding missing required non-empty field group(s): {}",
            missing.join("; ")
        ))
    }
}

/// `str(value or "").strip()`.
fn clean_or(value: Option<&Value>) -> String {
    match value.filter(|value| truthy(value)) {
        Some(value) => clean(Some(value)),
        None => String::new(),
    }
}

/// Python's `_clean_text`: `""` for `None`, otherwise `str(value).strip()`.
fn clean(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => python_str(value).trim_matches(python_space).to_owned(),
    }
}

/// `a or b`: the first truthy value, else the last.
fn either<'a>(finding: &'a Map<String, Value>, first: &str, second: &str) -> Option<&'a Value> {
    finding
        .get(first)
        .filter(|value| truthy(value))
        .or_else(|| finding.get(second))
}

/// Python's `short_hash`: the first `length` hex digits of the text's SHA-256.
pub(super) fn short_hash(text: &str, length: usize) -> String {
    let mut digest = gobby_core::api_key_format::hash(text);
    digest.truncate(length);
    digest
}

/// Python's `slugify`. Slugs are ASCII, so byte and code point lengths agree.
fn slugify(text: &str, max_length: usize, hashed: bool) -> String {
    let mut slug = slug(text);
    if hashed || slug.len() > max_length {
        let prefix = slug[..max_length.saturating_sub(13).min(slug.len())].trim_matches('-');
        let prefix = if prefix.is_empty() { "value" } else { prefix };
        slug = format!("{prefix}-{}", short_hash(text, 12));
    }
    slug[..max_length.min(slug.len())]
        .trim_matches('-')
        .to_owned()
}

/// Python's `pattern_key_for`.
pub(super) fn pattern_key(pattern_id: &str) -> String {
    slugify(pattern_id, 64, pattern_id.chars().count() > 52)
}

/// Python's `_json_blob`: `None` becomes `{}`.
fn json_blob(value: Option<&Value>) -> String {
    let value = match value {
        None | Some(Value::Null) => &json!({}),
        Some(value) => value,
    };
    dumps(&Json::from(value), BLOB).unwrap_or_default()
}

/// Python's `normalize_identity_text`: stripped, lowercased, whitespace runs as one space.
fn identity_text(value: Option<&Value>) -> String {
    let text = match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => python_str(value),
    };
    let mut normalized = String::with_capacity(text.len());
    let mut spaced = false;
    for character in text.trim_matches(python_space).to_lowercase().chars() {
        if python_space(character) {
            if !spaced {
                normalized.push(' ');
            }
            spaced = true;
        } else {
            normalized.push(character);
            spaced = false;
        }
    }
    normalized
}

/// Python's `_encode_parts`: each part prefixed by its length in code points.
fn encode_parts<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    parts
        .into_iter()
        .map(|part| format!("{}:{part}", part.chars().count()))
        .collect()
}

/// Python's `derive_finding_fingerprint`.
pub(super) fn fingerprint(finding: &Map<String, Value>) -> String {
    if let Some(native) = finding
        .get("finding_fingerprint")
        .filter(|value| truthy(value))
    {
        return python_str(native);
    }
    let fields = [
        ("rule_id", finding.get("rule_id")),
        ("principle", finding.get("principle")),
        ("title_or_message", either(finding, "title", "message")),
        ("path", finding.get("path")),
        ("symbol", finding.get("symbol")),
        ("diagnostic_format", finding.get("diagnostic_format")),
    ]
    .map(|(name, value)| (name, identity_text(value)));
    let normalized = if fields.iter().any(|(_, value)| !value.is_empty()) {
        encode_parts(
            fields
                .iter()
                .flat_map(|(name, value)| [*name, value.as_str()]),
        )
    } else {
        let canonical = dumps(
            &Json::from(&Value::Object(finding.clone())),
            gobby_core::json::RAW_CANONICAL,
        )
        .unwrap_or_default();
        identity_text(Some(&Value::String(canonical)))
    };
    format!("derived:{}", short_hash(&normalized, 16))
}

/// Python's `build_occurrence_key`.
pub(super) fn occurrence_key(source_review: &str, fingerprint: &str) -> String {
    encode_parts([source_review, fingerprint])
}

/// Python's `occurrence_tag`.
pub(super) fn occurrence_tag(occurrence_key: &str) -> String {
    format!("occurrence:{}", short_hash(occurrence_key, 12))
}

/// Python's `has_verified_fix`.
pub(super) fn has_verified_fix(evidence: &Map<String, Value>) -> bool {
    VERIFIED_FIX_KEYS
        .iter()
        .any(|key| evidence.get(*key).is_some_and(truthy))
}

fn validate_check_key(value: &Value) -> Result<String, String> {
    match value {
        Value::String(key) if valid_check_key(key) => Ok(key.clone()),
        other => Err(format!("Invalid check key: {}", python_repr(other))),
    }
}

/// `^[a-z0-9]+(?:-[a-z0-9]+)*$`.
fn valid_check_key(key: &str) -> bool {
    key.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Identity {
    pub pattern_id: String,
    pub pattern_key: String,
    lesson_type: String,
    pub promotable: bool,
}

/// Python's `derive_lesson_identity`.
fn identity(finding: &Map<String, Value>) -> Result<Identity, String> {
    let lesson_type = match finding.get("lesson_type").filter(|value| truthy(value)) {
        Some(value) => slugify(&python_str(value), 40, false),
        None => slugify("review-signal", 40, false),
    };
    let build = |pattern_id: String, promotable| Identity {
        pattern_key: pattern_key(&pattern_id),
        pattern_id,
        lesson_type: lesson_type.clone(),
        promotable,
    };
    let explicit = clean(finding.get("pattern_id"));
    if !explicit.is_empty() {
        class_scoped(&explicit, &lesson_type, finding)?;
        return Ok(build(explicit, true));
    }
    let principle = clean(finding.get("principle"));
    if !principle.is_empty() {
        let derived = format!("{lesson_type}:{}", slugify(&principle, 72, true));
        return Ok(build(derived, true));
    }
    let basis = match either(finding, "title", "message").filter(|value| truthy(value)) {
        Some(value) => clean(Some(value)),
        None => json_blob(Some(&Value::Object(finding.clone()))),
    };
    Ok(build(
        format!("non-promotable:{}", short_hash(&basis, 16)),
        false,
    ))
}

/// Python's `_validate_class_scoped_identity`.
fn class_scoped(
    pattern_id: &str,
    lesson_type: &str,
    finding: &Map<String, Value>,
) -> Result<(), String> {
    let plan = pattern_id.starts_with("plan-review:");
    if !plan && !pattern_id.starts_with("epic-qa:") {
        return Ok(());
    }
    let Some(raw) = finding.get("check_key").filter(|value| value.is_string()) else {
        return Err("Class-scoped lesson identity requires an explicit check_key".to_owned());
    };
    let check_key = validate_check_key(raw)?;
    let expected = if plan {
        let category = clean(finding.get("category"));
        if category.is_empty() {
            return Err("plan-review lesson identity requires an explicit category".to_owned());
        }
        format!(
            "plan-review:{lesson_type}:{}:{check_key}",
            slugify(&category, 48, false)
        )
    } else {
        format!("epic-qa:{lesson_type}:{check_key}")
    };
    if pattern_id == expected {
        Ok(())
    } else {
        Err(format!(
            "Class-scoped pattern_id must be {}",
            python_repr(&Value::String(expected))
        ))
    }
}

/// What a record call says about its lesson.
pub(super) struct Call<'a> {
    pub source_kind: &'a str,
    pub domain: &'a str,
    pub source: &'a str,
    pub source_review: &'a str,
    pub decision: &'a str,
    pub finding: &'a Map<String, Value>,
    pub evidence: &'a Map<String, Value>,
    pub repo: Option<&'a str>,
    pub language: Option<&'a str>,
    pub risk: &'a str,
}

/// The first half of Python's `normalize_lesson`: every refusal that precedes path work.
pub(super) struct Checked {
    pub identity: Identity,
    risk: String,
    guardrail_target: String,
    check_key_tag: Option<String>,
}

pub(super) fn check(call: &Call<'_>) -> Result<Checked, String> {
    member(call.risk, &RISKS, "risk")?;
    let risk = call.risk.to_owned();
    let guardrail_target = clean(call.finding.get("guardrail_target"));
    if !guardrail_target.is_empty() {
        member(&guardrail_target, &GUARDRAIL_TARGETS, "guardrail_target")?;
    }
    let identity = identity(call.finding)?;
    let check_key_tag = match call.finding.get("check_key") {
        Some(key) => Some(format!("check-key:{}", validate_check_key(key)?)),
        None => None,
    };
    Ok(Checked {
        identity,
        risk,
        guardrail_target,
        check_key_tag,
    })
}

/// A lesson ready to store.
pub(super) struct Lesson {
    pub tags: Vec<String>,
    pub content: String,
    pub rationale: String,
}

/// The rest of Python's `normalize_lesson`, given the lesson's normalized file paths.
pub(super) fn lesson(
    call: &Call<'_>,
    checked: &Checked,
    fingerprint: &str,
    occurrence_key: &str,
    paths: &[String],
) -> Lesson {
    let finding = call.finding;
    let identity = &checked.identity;
    let mut tags = vec![
        "review-lesson".to_owned(),
        call.decision.to_owned(),
        format!("source-kind:{}", call.source_kind),
        format!("lesson-domain:{}", call.domain),
        format!("source:{}", slugify(call.source, 48, false)),
        format!("pattern:{}", identity.pattern_key),
        format!("fingerprint:{}", short_hash(fingerprint, 12)),
        occurrence_tag(occurrence_key),
        format!("lesson-type:{}", identity.lesson_type),
    ];
    tags.extend(checked.check_key_tag.clone());
    let category = clean(finding.get("category"));
    if !category.is_empty() {
        tags.push(format!("category:{}", slugify(&category, 48, false)));
    }
    if let Some(language) = call.language.filter(|language| !language.is_empty()) {
        tags.push(format!("lang:{}", slugify(language, 48, false)));
    }
    if let Some(repo) = call.repo.filter(|repo| !repo.is_empty()) {
        tags.push(format!("repo:{}", slugify(repo, 48, true)));
    }
    for (field, prefix) in [("rule_id", "rule"), ("severity", "severity")] {
        if let Some(value) = finding.get(field).filter(|value| truthy(value)) {
            tags.push(format!(
                "{prefix}:{}",
                slugify(&python_str(value), 48, false)
            ));
        }
    }
    if paths.is_empty() {
        tags.push("scope:unscoped".to_owned());
    }
    tags.extend(
        paths
            .iter()
            .map(|path| format!("path:{}", short_hash(path, 12))),
    );
    if !identity.promotable {
        tags.push("non-promotable".to_owned());
    }
    let mut unique = Vec::with_capacity(tags.len());
    for tag in tags {
        if !unique.contains(&tag) {
            unique.push(tag);
        }
    }
    let rationale = format!(
        "Confirmed review finding ({}): recurring pattern worth re-serving when similar code \
         is reviewed",
        match finding.get("check_key").filter(|value| truthy(value)) {
            Some(value) => python_str(value),
            None => "unspecified".to_owned(),
        }
    );
    Lesson {
        tags: unique,
        content: content(call, checked, fingerprint, occurrence_key),
        rationale,
    }
}

/// Python's `render_lesson_content`.
fn content(call: &Call<'_>, checked: &Checked, fingerprint: &str, occurrence_key: &str) -> String {
    let finding = call.finding;
    let field = |name: &str| clean(finding.get(name));
    let title = match either(finding, "title", "message").filter(|value| truthy(value)) {
        Some(value) => clean(Some(value)),
        None => "Review lesson".to_owned(),
    };
    let diagnostic_format = match finding
        .get("diagnostic_format")
        .filter(|value| truthy(value))
    {
        Some(value) => clean(Some(value)),
        None => "raw".to_owned(),
    };
    let identity = &checked.identity;
    let lines = [
        format!("# Review Lesson: {title}"),
        String::new(),
        "## Identity".to_owned(),
        format!("- pattern_id: {}", identity.pattern_id),
        format!("- pattern_key: {}", identity.pattern_key),
        format!("- promotable: {}", identity.promotable),
        format!("- finding_fingerprint: {fingerprint}"),
        format!("- occurrence_key: {occurrence_key}"),
        String::new(),
        "## Provenance".to_owned(),
        format!("- source_kind: {}", call.source_kind),
        format!("- source: {}", call.source),
        format!("- source_review: {}", call.source_review),
        format!("- decision: {}", call.decision),
        format!("- risk: {}", checked.risk),
        format!("- repo: {}", call.repo.unwrap_or_default()),
        format!("- language: {}", call.language.unwrap_or_default()),
        format!("- guardrail_target: {}", checked.guardrail_target),
        String::new(),
        "## Lesson".to_owned(),
        format!("- principle: {}", field("principle")),
        format!("- root_cause: {}", field("root_cause")),
        format!("- prevention: {}", field("prevention")),
        String::new(),
        "## Diagnostic".to_owned(),
        format!("- title: {}", field("title")),
        format!("- message: {}", field("message")),
        format!("- rule_id: {}", field("rule_id")),
        format!("- rule_url: {}", field("rule_url")),
        format!("- severity: {}", field("severity")),
        format!("- path: {}", field("path")),
        format!("- start_line: {}", field("start_line")),
        format!("- end_line: {}", field("end_line")),
        format!("- symbol: {}", field("symbol")),
        format!("- diagnostic_format: {diagnostic_format}"),
        format!("- suggestion: {}", field("suggestion")),
        format!("- query_hints: {}", json_blob(finding.get("query_hints"))),
        String::new(),
        "## Evidence".to_owned(),
        json_blob(Some(&Value::Object(call.evidence.clone()))),
    ];
    lines.join("\n").trim_matches(python_space).to_owned()
}
