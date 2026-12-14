//! Scoped, read-only rule selection from the hub.
//!
//! Ports `RuleDefinitionManager.list_by_event` (src/gobby/storage/definitions/rules.py:415-454,
//! through `list_definition_rows` in src/gobby/storage/definitions/_shared.py:272), the row's
//! NULL-priority default (rules.py:98) and the selection order of `_load_rules`
//! (src/gobby/workflows/engine/rule_selection.py:28-64). The revision is the durable `rules` row of
//! `definition_revisions` (src/gobby/storage/definitions/revisions.py:119-132). Under DR7 any
//! failed read is `DefinitionsUnavailable`, which carries no detail: database errors can name
//! connection settings, and rows can carry user text.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::RuleTriggerEvent;

/// The priority Python reads for a row whose priority is NULL (rules.py:98).
const DEFAULT_PRIORITY: i32 = 100;

/// The rule definitions could not be read. The lookup fails closed and serves no cached rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefinitionsUnavailable;

impl fmt::Display for DefinitionsUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("rule definitions unavailable")
    }
}

impl std::error::Error for DefinitionsUnavailable {}

/// One enabled, undeleted rule row as stored, before its body is validated.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredRule {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub priority: i32,
    /// `None` when the stored JSON holds a value `serde_json` cannot represent. The cache skips
    /// and counts that row like any other invalid body.
    pub definition: Option<Value>,
    /// The `rule_definitions.tags` column, apart from the body, as Python decodes it: a list
    /// from array text or from a JSON string holding list text, each element rendered as
    /// `str()` renders it; any other value reads as no tags.
    pub tags: Vec<String>,
    /// The `rule_definitions.source` column, apart from the body: `installed`, `custom` or
    /// `project`, which the schema guarantees.
    pub source: String,
}

/// Where rule rows and their revision come from.
pub trait RuleDefinitionSource {
    /// The current `rules` revision. A domain with no row reads as 0.
    fn revision(&self) -> impl Future<Output = Result<i64, DefinitionsUnavailable>> + Send;

    /// Enabled, undeleted rows whose event is one of `triggers`, deduplicated by ID and ordered
    /// by `(priority, first trigger index, name)`. `None` reads global rows only; `Some` reads
    /// global rows plus that project's rows.
    fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> impl Future<Output = Result<Vec<StoredRule>, DefinitionsUnavailable>> + Send;
}

/// The hub-backed rule source.
pub struct RuleRepository {
    pool: Arc<Pool>,
}

impl RuleRepository {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// The repository's pool, for the engine's revision-vector read over the same connections.
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }
}

const REVISION_SQL: &str = "SELECT revision FROM definition_revisions WHERE domain = 'rules'";

// A NULL $2 matches no project row, so `None` reads global rows only. The ORDER BY gives the
// within-key order Python inherits from its query (`ORDER BY priority, name`).
const ROWS_SQL: &str = "SELECT id, project_id, name, priority, definition_json::text, \
     definition_json->>'event', tags::text, source \
     FROM rule_definitions \
     WHERE deleted_at IS NULL AND enabled = true \
     AND (project_id IS NULL OR project_id = $2::uuid) \
     AND definition_json->>'event' = ANY($1::text[]) \
     ORDER BY priority, name";

impl RuleDefinitionSource for RuleRepository {
    async fn revision(&self) -> Result<i64, DefinitionsUnavailable> {
        let client = self.pool.get().await.map_err(|_| DefinitionsUnavailable)?;
        let row = client
            .query_opt(REVISION_SQL, &[])
            .await
            .map_err(|_| DefinitionsUnavailable)?;
        match row {
            Some(row) => row.try_get(0).map_err(|_| DefinitionsUnavailable),
            None => Ok(0),
        }
    }

    async fn load(
        &self,
        triggers: &[RuleTriggerEvent],
        project_id: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        if triggers.is_empty() {
            return Ok(Vec::new());
        }
        let events: Vec<&str> = triggers.iter().map(|trigger| trigger.as_str()).collect();
        let client = self.pool.get().await.map_err(|_| DefinitionsUnavailable)?;
        let rows = client
            .query(ROWS_SQL, &[&events, &project_id])
            .await
            .map_err(|_| DefinitionsUnavailable)?;
        let mut ordered = Vec::with_capacity(rows.len());
        for row in &rows {
            let read = || -> Option<(usize, StoredRule)> {
                let event: String = row.try_get(5).ok()?;
                // A row has one event, so its first trigger index is where that event first
                // appears; Python skips the row at later occurrences (rule_selection.py:44-46).
                let trigger_index = events.iter().position(|wanted| *wanted == event)?;
                let text: String = row.try_get(4).ok()?;
                let stored = StoredRule {
                    id: row.try_get(0).ok()?,
                    project_id: row.try_get(1).ok()?,
                    name: row.try_get(2).ok()?,
                    priority: row
                        .try_get::<_, Option<i32>>(3)
                        .ok()?
                        .unwrap_or(DEFAULT_PRIORITY),
                    // PostgreSQL emits only valid JSON, so a decode failure is a value out of
                    // `serde_json`'s range, a property of the body rather than of the read.
                    definition: serde_json::from_str(&text).ok(),
                    tags: decode_tags(row.try_get(6).ok()?),
                    source: row.try_get(7).ok()?,
                };
                Some((trigger_index, stored))
            };
            ordered.push(read().ok_or(DefinitionsUnavailable)?);
        }
        // Stable, so ties keep the query's order, as Python's `list.sort` does (:62).
        ordered.sort_by(|(left_index, left), (right_index, right)| {
            (left.priority, left_index, &left.name).cmp(&(right.priority, right_index, &right.name))
        });
        Ok(ordered.into_iter().map(|(_, stored)| stored).collect())
    }
}

/// `decode_json_list` over the stored tags text (src/gobby/storage/definitions/_shared.py:97).
/// Python's pool hands an array on as JSON text and a scalar as its value
/// (src/gobby/storage/hub/postgres_pool.py:703-707), so a JSON string holding list text also
/// reads as that list.
/// Floats, integers wider than 64 bits, and nested containers may render differently
/// from Python's `str()`.
pub fn decode_tags(text: Option<String>) -> Vec<String> {
    let items = match text.and_then(|text| serde_json::from_str(&text).ok()) {
        Some(Value::Array(items)) => items,
        Some(Value::String(inner)) => match serde_json::from_str(&inner) {
            Ok(Value::Array(items)) => items,
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    items.into_iter().map(python_str).collect()
}

/// `str()` of a decoded JSON element. Strings, 64-bit integers, booleans and null match
/// Python; a float, a wider integer or a nested container renders as its JSON text, where
/// Python's `str()` can differ.
fn python_str(item: Value) -> String {
    match item {
        Value::String(text) => text,
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}
