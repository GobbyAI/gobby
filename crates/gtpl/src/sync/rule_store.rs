//! Database mutations for rule publication and disposition migration.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

use gobby_core::postgres_pool::{Pool, Transaction as PoolTransaction, TransactionError};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio_postgres::{Error, Row};

use super::BUNDLED_TAG;
use super::revisions::{database_error, pool_database_error, touch_revision_in_pool};
use crate::agent_model::python::{integer_text, lax_int, repr};

const PROJECT_IMPORT_TAG: &str = "project-workflow-import";
const REGEX_CAP_KEY: &str = "workflow.definition_regex_max_length";
const DEFAULT_REGEX_CAP: usize = 2048;
// An unchanged locked JSONB body need not be revalidated against a lowered cap.
const SELECT_REGEX_CAP: &str = "SELECT (SELECT value FROM config_store WHERE key = $1)
    WHERE NOT EXISTS (
        SELECT 1 FROM rule_definitions
        WHERE id = $2::text::uuid AND definition_json IS NOT DISTINCT FROM $3::text::jsonb
    )";
// The Python config reader uses json.loads and Pydantic's integer conversion.
const PYTHON_MAX_INTEGER_DIGITS: usize = 4300;

/// A rule publication and its ownership metadata.
pub struct RuleWrite<'a> {
    pub name: &'a str,
    pub definition: PreparedRule,
    pub project_id: Option<&'a str>,
    pub sources: Option<&'a Value>,
    pub sync_tag: &'a str,
    pub override_bundled: bool,
}

/// A normalized rule body and the fields projected into its registry row.
pub struct PreparedRule {
    pub body: Value,
    pub description: Option<String>,
    pub enabled: bool,
    pub priority: String,
    pub tags: Vec<Value>,
}

pub(super) enum Publication {
    Created,
    Updated,
    Skipped,
}

/// A database failure or a rejected regex cap during publication.
#[derive(Debug)]
pub enum PublishError {
    Database(Error),
    Pool(TransactionError),
    RegexCap(String),
    /// The stored cap is not JSON.
    CapNotJson,
}

impl From<Error> for PublishError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

impl From<TransactionError> for PublishError {
    fn from(error: TransactionError) -> Self {
        Self::Pool(error)
    }
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => f.write_str(&database_error(error)),
            Self::Pool(TransactionError::Server(error)) => f.write_str(&database_error(error)),
            Self::Pool(error) => error.fmt(f),
            Self::RegexCap(message) => f.write_str(message),
            Self::CapNotJson => {
                write!(f, "Invalid value for {REGEX_CAP_KEY}: invalid JSON value")
            }
        }
    }
}

impl PublishError {
    pub(super) fn message(self) -> String {
        match self {
            Self::Pool(error) => pool_database_error(error),
            error => error.to_string(),
        }
    }
}

impl std::error::Error for PublishError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Pool(error) => Some(error),
            Self::RegexCap(_) | Self::CapNotJson => None,
        }
    }
}

struct ExistingRule {
    id: String,
    project_id: Option<String>,
    source: String,
    tags: Option<String>,
    deleted: bool,
}

impl ExistingRule {
    fn managed_by(&self, rule: &RuleWrite<'_>) -> bool {
        let scope = self.project_id.as_deref();
        self.source == "installed"
            && (scope.is_none() || scope == rule.project_id)
            && (has_tag(self.tags.as_deref(), rule.sync_tag)
                || (scope.is_some()
                    && scope == rule.project_id
                    && has_tag(self.tags.as_deref(), PROJECT_IMPORT_TAG)))
    }
}

fn has_tag(tags: Option<&str>, tag: &str) -> bool {
    tags.and_then(|tags| serde_json::from_str::<Vec<Value>>(tags).ok())
        .is_some_and(|tags| tags.iter().any(|value| value.as_str() == Some(tag)))
}

pub(super) async fn bundled_collision(
    pool: &Pool,
    name: &str,
    tag: &str,
) -> Result<bool, TransactionError> {
    if tag == BUNDLED_TAG {
        return Ok(false);
    }
    let row = pool
        .transaction(None, async |txn| {
            txn.query_opt(
                "SELECT tags::text FROM rule_definitions
             WHERE name = $1 AND project_id IS NULL AND deleted_at IS NULL",
                &[&name],
            )
            .await
        })
        .await?;
    Ok(row.is_some_and(|row| has_tag(row.get::<_, Option<&str>>(0), BUNDLED_TAG)))
}

pub(super) async fn publish(
    pool: &Pool,
    mut rule: RuleWrite<'_>,
) -> Result<Publication, PublishError> {
    let body = rule.definition.body.to_string();
    let sources = rule.sources.map(Value::to_string);
    let committed = pool.transaction(None, async |txn| {
    let existing = txn
        .query_opt(
            "SELECT id::text, project_id::text, source, tags::text, deleted_at IS NOT NULL
             FROM rule_definitions
             WHERE name = $1 AND (project_id IS NULL OR project_id = $2::text::uuid)
             ORDER BY project_id NULLS LAST LIMIT 1 FOR UPDATE",
            &[&rule.name, &rule.project_id],
        )
        .await?
        .map(|row| ExistingRule {
            id: row.get(0),
            project_id: row.get(1),
            source: row.get(2),
            tags: row.get(3),
            deleted: row.get(4),
        })
        .filter(|row| !rule.override_bundled || row.project_id.as_deref() == rule.project_id);

    if let Some(existing) = &existing
        && rule.override_bundled
        && has_tag(existing.tags.as_deref(), BUNDLED_TAG)
        && !rule
            .definition
            .tags
            .iter()
            .any(|value| value.as_str() == Some(BUNDLED_TAG))
    {
        rule.definition.tags.push(Value::from(BUNDLED_TAG));
    }

    let tags = Value::Array(std::mem::take(&mut rule.definition.tags)).to_string();
    if let Some(existing) = &existing {
        if rule.override_bundled || existing.managed_by(&rule) {
            validate_regex_cap_in_pool(txn, &rule, &body, Some(&existing.id), &|_| Vec::new()).await?;
            let updated = txn
                .execute(
                    "UPDATE rule_definitions
                     SET project_id = $2::text::uuid, definition_json = $3::text::jsonb,
                         description = $4, enabled = CASE WHEN enabled_pinned THEN enabled ELSE $5 END,
                         priority = $6::text::numeric::integer, sources = $7::text::jsonb, tags = $8::text::jsonb,
                         deleted_at = NULL, updated_at = clock_timestamp()
                     WHERE id = $1::text::uuid AND (
                         deleted_at IS NOT NULL OR project_id IS DISTINCT FROM $2::text::uuid
                         OR definition_json IS DISTINCT FROM $3::text::jsonb
                         OR description IS DISTINCT FROM $4
                         OR (NOT enabled_pinned AND enabled IS DISTINCT FROM $5)
                         OR priority IS DISTINCT FROM $6::text::numeric::integer
                         OR sources IS DISTINCT FROM $7::text::jsonb
                         OR tags IS DISTINCT FROM $8::text::jsonb)",
                    &[
                        &existing.id,
                        &rule.project_id,
                        &body,
                        &rule.definition.description,
                        &rule.definition.enabled,
                        &rule.definition.priority,
                        &sources,
                        &tags,
                    ],
                )
                .await?;
            if updated == 0 {
                return Ok::<_, PublishError>(Ok(Publication::Skipped));
            }
            touch_revision_in_pool(txn, "rules").await?;
            return Ok(Ok(Publication::Updated));
        }
        if !existing.deleted {
            return Ok(Ok(Publication::Skipped));
        }
    }

    // Validate adoption before deleting the custom tombstone.
    validate_regex_cap_in_pool(txn, &rule, &body, None, &|_| Vec::new()).await?;
    if let Some(existing) = existing {
        txn.execute(
            "DELETE FROM rule_definitions WHERE id = $1::text::uuid",
            &[&existing.id],
        )
        .await?;
        touch_revision_in_pool(txn, "rules").await?;
        return Ok(Err(tags));
    }
    insert(txn, &rule, &body, &sources, &tags).await?;
    Ok(Ok(Publication::Created))
    }).await?;

    let tags = match committed {
        Ok(publication) => return Ok(publication),
        Err(tags) => tags,
    };
    pool.transaction(None, async |txn| {
        insert(txn, &rule, &body, &sources, &tags).await
    })
    .await?;
    Ok(Publication::Created)
}

async fn insert(
    txn: &PoolTransaction<'_>,
    rule: &RuleWrite<'_>,
    body: &str,
    sources: &Option<String>,
    tags: &str,
) -> Result<(), TransactionError> {
    txn.execute(
        "INSERT INTO rule_definitions
             (id, name, project_id, definition_json, description, enabled, priority, sources, tags)
         VALUES (gen_random_uuid(), $1, $2::text::uuid, $3::text::jsonb, $4, $5, $6::text::numeric::integer,
                 $7::text::jsonb, $8::text::jsonb)",
        &[
            &rule.name,
            &rule.project_id,
            &body,
            &rule.definition.description,
            &rule.definition.enabled,
            &rule.definition.priority,
            sources,
            &tags,
        ],
    )
    .await?;
    touch_revision_in_pool(txn, "rules").await
}

/// Enforce the regex cap before publishing a rule in a pool transaction.
/// The caller supplies an ordered literal inventory for non-plain string values.
/// When updating an existing row, lock it in this transaction before calling.
pub async fn validate_regex_cap_in_pool(
    txn: &PoolTransaction<'_>,
    rule: &RuleWrite<'_>,
    body: &str,
    existing_id: Option<&str>,
    extract: &(dyn Fn(&str) -> Vec<String> + Sync),
) -> Result<(), PublishError> {
    validate_regex_cap_with(rule.name, &rule.definition.body, extract, async || {
        Ok(txn
            .query_opt(SELECT_REGEX_CAP, &[&REGEX_CAP_KEY, &existing_id, &body])
            .await?)
    })
    .await
}

/// Reads the literal regexes a definition's string carries, in order. The daemon supplies it:
/// the condition and template parsers are above this crate.
pub type RegexExtractor = fn(&str) -> Vec<String>;

/// Enforce the regex cap on a definition's body ahead of its write
/// (`storage/definition_validation.py:12-28`), in the write's own transaction: its regex
/// fields, and the regexes `extract` reads from its other strings.
pub(crate) async fn validate_regex_cap(
    txn: &PoolTransaction<'_>,
    name: &str,
    body: &Value,
    extract: RegexExtractor,
) -> Result<(), PublishError> {
    validate_regex_cap_with(name, body, &extract, async || {
        Ok(txn
            .query_opt(SELECT_REGEX_CAP, &[&REGEX_CAP_KEY, &None::<&str>, &"null"])
            .await?)
    })
    .await
}

async fn validate_regex_cap_with(
    name: &str,
    body: &Value,
    extract: &(dyn Fn(&str) -> Vec<String> + Sync),
    load_cap: impl AsyncFnOnce() -> Result<Option<Row>, PublishError>,
) -> Result<(), PublishError> {
    let mut patterns = Vec::new();
    collect_regex_fields(body, "", &mut patterns, extract);
    if patterns.is_empty() {
        return Ok(());
    }

    let Some(row) = load_cap().await? else {
        return Ok(());
    };
    let raw: Option<String> = row.get(0);
    let cap = match raw {
        None => DEFAULT_REGEX_CAP,
        Some(raw) => {
            let raw = serde_json::from_str(&raw).map_err(|_| PublishError::CapNotJson)?;
            parse_regex_cap(raw).map_err(|reason| {
                PublishError::RegexCap(format!("Invalid value for {REGEX_CAP_KEY}: {reason}"))
            })?
        }
    };
    for (field, pattern) in patterns {
        let length = pattern.chars().count();
        if length > cap {
            return Err(PublishError::RegexCap(format!(
                "Definition {} field {}: regex length {length} exceeds configured cap {cap}",
                repr(name),
                repr(&field)
            )));
        }
    }
    Ok(())
}

fn parse_regex_cap(raw: &RawValue) -> Result<usize, &'static str> {
    const INVALID_INTEGER: &str = "expected a positive integer";
    let text = raw.get();
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.bytes().all(|byte| byte.is_ascii_digit()) {
        if digits.len() > PYTHON_MAX_INTEGER_DIGITS {
            return Err("invalid JSON value");
        }
        return positive_decimal_cap(text).ok_or(INVALID_INTEGER);
    }

    let value = serde_json::from_str(text).map_err(|_| INVALID_INTEGER)?;
    let cap = match &value {
        Value::String(text) => integer_text(text).and_then(|text| positive_decimal_cap(&text)),
        // 2^63 is the first positive float outside Pydantic's integer range.
        Value::Number(number)
            if number
                .as_f64()
                .is_some_and(|n| n >= 9_223_372_036_854_775_808.0) =>
        {
            None
        }
        _ => lax_int(&value)
            .ok()
            .filter(|cap| *cap > 0)
            .map(|cap| usize::try_from(cap).unwrap_or(usize::MAX)),
    };
    cap.ok_or(INVALID_INTEGER)
}

fn positive_decimal_cap(text: &str) -> Option<usize> {
    let digits = text
        .strip_prefix('+')
        .unwrap_or(text)
        .trim_start_matches('0');
    if digits.is_empty() || digits.starts_with('-') || digits.len() > PYTHON_MAX_INTEGER_DIGITS {
        return None;
    }
    // Any positive cap larger than usize already exceeds every Rust string length.
    Some(digits.parse().unwrap_or(usize::MAX))
}

/// Collect plain regex fields and caller-extracted literal patterns in document order.
/// Plain fields are handled directly; the extractor sees only other string values.
pub fn collect_regex_fields<'a>(
    value: &'a Value,
    path: &str,
    patterns: &mut Vec<(String, Cow<'a, str>)>,
    extract: &(dyn Fn(&str) -> Vec<String> + Sync),
) {
    match value {
        Value::Object(entries) => {
            for (key, value) in entries {
                let field = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if matches!(key.as_str(), "pattern" | "regex")
                    || key.ends_with("_pattern")
                    || key.ends_with("_regex")
                {
                    if let Some(pattern) = value.as_str() {
                        patterns.push((field, Cow::Borrowed(pattern)));
                    } else if let Some(values) = value.as_array() {
                        for (index, pattern) in values.iter().enumerate() {
                            if let Some(pattern) = pattern.as_str() {
                                patterns
                                    .push((format!("{field}[{index}]"), Cow::Borrowed(pattern)));
                            }
                        }
                    }
                } else {
                    collect_regex_fields(value, &field, patterns, extract);
                }
            }
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                collect_regex_fields(value, &format!("{path}[{index}]"), patterns, extract);
            }
        }
        Value::String(text) => {
            patterns.extend(
                extract(text)
                    .into_iter()
                    .map(|pattern| (path.to_owned(), Cow::Owned(pattern))),
            );
        }
        _ => {}
    }
}

pub(super) async fn retire_missing(
    pool: &Pool,
    on_disk: &HashSet<(String, Option<String>)>,
    tag: &str,
    project_id: Option<&str>,
    orphaned: &mut usize,
) -> Result<(), TransactionError> {
    let rows = pool
        .transaction(None, async |txn| {
            txn.query(
                "SELECT id::text, name, project_id::text, updated_at::text
             FROM rule_definitions
             WHERE deleted_at IS NULL AND source = 'installed' AND tags ? $1
                 AND (project_id IS NULL OR project_id = $2::text::uuid)
             ORDER BY name",
                &[&tag, &project_id],
            )
            .await
        })
        .await?;
    for row in rows {
        if on_disk.contains(&(row.get(1), row.get(2))) {
            continue;
        }
        let id: &str = row.get(0);
        let stamp: &str = row.get(3);
        let count = pool
            .transaction(None, async |txn| {
                let count = txn
                    .execute(
                        "UPDATE rule_definitions
                 SET deleted_at = clock_timestamp(), updated_at = clock_timestamp()
                 WHERE id = $1::text::uuid AND deleted_at IS NULL
                     AND updated_at = $2::text::timestamptz",
                        &[&id, &stamp],
                    )
                    .await?;
                if count > 0 {
                    touch_revision_in_pool(txn, "rules").await?;
                }
                Ok::<_, TransactionError>(count)
            })
            .await?;
        *orphaned += usize::from(count > 0);
    }
    Ok(())
}

#[cfg(test)]
mod inventory_tests {
    use super::*;

    #[test]
    fn regex_inventory_combines_plain_fields_and_callback_in_document_order() {
        let body = serde_json::json!({
            "description": "label",
            "pattern": "a",
            "items": [{"note": "label", "regex": ["b", "c"], "number": 1}],
        });
        let mut inventory = Vec::new();
        collect_regex_fields(&body, "", &mut inventory, &|text| {
            if text == "label" {
                vec!["first".into(), "second".into()]
            } else {
                Vec::new()
            }
        });
        let actual: Vec<_> = inventory
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_ref()))
            .collect();
        assert_eq!(
            actual,
            [
                ("description", "first"),
                ("description", "second"),
                ("pattern", "a"),
                ("items[0].note", "first"),
                ("items[0].note", "second"),
                ("items[0].regex[0]", "b"),
                ("items[0].regex[1]", "c"),
            ]
        );
    }

    #[test]
    fn regex_inventory_only_extracts_other_strings_and_keeps_plain_control() {
        let body = serde_json::json!({
            "pattern": "label",
            "line_regex": ["label"],
            "description": "note",
            "items": ["label"],
        });
        let mut inventory = Vec::new();
        collect_regex_fields(&body, "", &mut inventory, &|text| {
            if text == "label" {
                vec!["literal".into()]
            } else {
                Vec::new()
            }
        });
        let actual: Vec<_> = inventory
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_ref()))
            .collect();
        assert_eq!(
            actual,
            [
                ("pattern", "label"),
                ("line_regex[0]", "label"),
                ("items[0]", "literal")
            ]
        );

        inventory.clear();
        collect_regex_fields(&body, "", &mut inventory, &|_| Vec::new());
        let actual: Vec<_> = inventory
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_ref()))
            .collect();
        assert_eq!(actual, [("pattern", "label"), ("line_regex[0]", "label")]);
    }
}
