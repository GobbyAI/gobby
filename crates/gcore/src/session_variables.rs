//! The session variable write shared with the Python daemon, and its `unlocked_tools` lease.
//!
//! Python's schema gate reads `session_variables.variables["unlocked_tools"]`
//! on every call, so the native write takes the same transaction-scoped
//! advisory lock as Python's `SessionVariableMutation`
//! (src/gobby/storage/hub/postgres_pool.py, `advisory_lock_keys`) and stores
//! the row delta of `SessionVariableManager.append_to_set_variable` with
//! `preserve_order=True` (src/gobby/workflows/state_manager.py,
//! `_mutate_variables` with `apply_defaults=True`). `mutate_in` is that
//! `_mutate_variables` for any declared key scope, inside a caller's transaction.

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};

/// The session variable that holds the schema leases, as `"server:tool"` entries.
pub const UNLOCKED_TOOLS: &str = "unlocked_tools";

const ACTIVE_TASK_ID: &str = "active_task_id";
const TASK_SELECTION_HISTORY: &str = "task_selection_history";

/// Python's `SessionVariableMutation` lock target: one session's variable row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionVariableMutation {
    pub session_id: Uuid,
}

/// The advisory lock keys Python's `advisory_lock_keys` gives this target.
pub fn advisory_lock_keys(lock: &SessionVariableMutation) -> Vec<String> {
    vec![format!("session_variable:{}", lock.session_id)]
}

impl LockTarget for SessionVariableMutation {
    /// Python's `SessionVariableMutation.PRIORITY`.
    fn priority(&self) -> i32 {
        950
    }

    fn keys(&self) -> Vec<String> {
        advisory_lock_keys(self)
    }
}

/// Python's `SessionVariableTransfer` lock target: several sessions' variable rows, locked in
/// sorted order. Held, it covers a `SessionVariableMutation` of any session it lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionVariableTransfer {
    session_ids: Vec<Uuid>,
}

impl SessionVariableTransfer {
    /// The sessions sorted and deduplicated, as Python's `__post_init__` stores them.
    pub fn new(session_ids: impl IntoIterator<Item = Uuid>) -> Self {
        // Uuid order is its lowercase hex text order, Python's `sorted` over the id strings.
        let mut session_ids: Vec<Uuid> = session_ids.into_iter().collect();
        session_ids.sort_unstable();
        session_ids.dedup();
        Self { session_ids }
    }

    pub fn session_ids(&self) -> &[Uuid] {
        &self.session_ids
    }
}

impl LockTarget for SessionVariableTransfer {
    /// Python's `SessionVariableTransfer.PRIORITY`.
    fn priority(&self) -> i32 {
        950
    }

    /// Each listed session's `SessionVariableMutation` key, in order.
    fn keys(&self) -> Vec<String> {
        self.session_ids
            .iter()
            .flat_map(|&session_id| advisory_lock_keys(&SessionVariableMutation { session_id }))
            .collect()
    }

    /// A held transfer covers each listed session's `SessionVariableMutation`.
    fn covers_member_keys(&self) -> bool {
        true
    }
}

/// A session variable write that did not commit.
#[derive(Debug, thiserror::Error)]
pub enum SessionVariableError {
    #[error(transparent)]
    Transaction(#[from] TransactionError),
    #[error("a stored session variable payload is not JSON")]
    Decode(#[from] serde_json::Error),
    #[error("mutation wrote undeclared variable keys: {0:?}")]
    Undeclared(Vec<String>),
}

/// The scoped read of `_SELECT_SCOPED_VARIABLES_TEXT`: the stored keys of the
/// scope, from a stored object root (any other root reads as `{}`).
///
/// The empty path yields the whole value unpacked, and `OFFSET 0` keeps the planner from
/// copying that expression into each use, so the state is unpacked once for all keys.
const SELECT_SCOPED: &str = "SELECT (SELECT COALESCE(jsonb_object_agg(key, stored -> key), \
     '{}'::jsonb) FROM unnest($1::text[]) AS requested(key) \
     WHERE jsonb_typeof(stored) = 'object' AND stored ? key)::text \
     FROM (SELECT variables #> '{}'::text[] AS stored FROM session_variables \
     WHERE session_id = $2 OFFSET 0) AS session_state";

/// `get_defaults_map(resolve_session_project_id(session))`: live, enabled
/// defaults of the session's project and the global ones, by name.
pub const SELECT_DEFAULTS: &str = "SELECT name, default_value::text, project_id IS NULL \
     FROM session_variable_defaults WHERE deleted_at IS NULL AND enabled = TRUE \
     AND (project_id IS NULL OR project_id = (SELECT project_id FROM sessions WHERE id = $1)) \
     ORDER BY name";

/// Python's `datetime.now(UTC).isoformat()`: microseconds only when non-zero.
const SELECT_NOW: &str = "SELECT to_char(t, 'YYYY-MM-DD\"T\"HH24:MI:SS') \
     || CASE WHEN to_char(t, 'US') = '000000' THEN '' ELSE '.' || to_char(t, 'US') END \
     || '+00:00' FROM (SELECT clock_timestamp() AT TIME ZONE 'UTC' AS t) AS clock";

/// `_UPDATE_SCOPED_VARIABLES`: defaults under the stored object, the scope
/// replaced by the mutated keys.
const UPDATE_SCOPED: &str = "UPDATE session_variables SET variables = \
     (($1::text::jsonb || CASE WHEN jsonb_typeof(variables) = 'object' THEN variables \
     ELSE '{}'::jsonb END) - $2::text[]) || $3::text::jsonb, \
     updated_at = $4::text::timestamptz WHERE session_id = $5";

/// Python's first insert: the defaults outside the scope, then the mutated keys.
const INSERT_ROW: &str = "INSERT INTO session_variables (session_id, variables, updated_at) \
     VALUES ($1, ($2::text::jsonb - $3::text[]) || $4::text::jsonb, $5::text::timestamptz)";

/// Appends `entry` to the session's `unlocked_tools` in first-seen order
/// without duplicates, writing Python's row delta under Python's lock.
pub async fn append_unlocked_tool(
    pool: &Pool,
    session_id: Uuid,
    entry: &str,
) -> Result<(), SessionVariableError> {
    let lock = SessionVariableMutation { session_id };
    pool.transaction(Some(&lock), async |txn| {
        mutate_in(txn, session_id, &[UNLOCKED_TOOLS], true, |variables| {
            let mut ordered: Vec<Value> = Vec::new();
            if let Some(Value::Array(stored)) = variables.get(UNLOCKED_TOOLS) {
                for item in stored {
                    if item.is_string() && !ordered.contains(item) {
                        ordered.push(item.clone());
                    }
                }
            }
            let entry = Value::String(entry.to_string());
            if !ordered.contains(&entry) {
                ordered.push(entry);
            }
            variables.insert(UNLOCKED_TOOLS.to_string(), Value::Array(ordered));
            ((), true)
        })
        .await
    })
    .await
}

/// Python's `append_to_set_variable` in the caller's transaction: `name` keeps only its
/// stored string entries, gains `values` without duplicates, and is sorted, or kept in
/// first-seen order when `preserve_order`. No values writes nothing.
pub async fn append_to_set_variable_in(
    txn: &Transaction<'_>,
    session_id: Uuid,
    name: &str,
    values: &[String],
    preserve_order: bool,
) -> Result<(), SessionVariableError> {
    if values.is_empty() {
        return Ok(());
    }
    mutate_in(txn, session_id, &[name], true, |variables| {
        let mut entries: Vec<String> = match variables.get(name) {
            Some(Value::Array(stored)) => stored
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        entries.extend(values.iter().cloned());
        if preserve_order {
            let mut seen = std::collections::HashSet::new();
            entries.retain(|entry| seen.insert(entry.clone()));
        } else {
            entries.sort_unstable();
            entries.dedup();
        }
        let entries = entries.into_iter().map(Value::String).collect();
        variables.insert(name.to_string(), Value::Array(entries));
        ((), true)
    })
    .await
}

/// Python's `merge_variables` without claim observation or reconciliation, in the caller's
/// transaction: the given keys replace their stored values, with no defaults applied.
/// No updates writes nothing.
pub async fn merge_variables_in(
    txn: &Transaction<'_>,
    session_id: Uuid,
    updates: &Map<String, Value>,
) -> Result<(), SessionVariableError> {
    if updates.is_empty() {
        return Ok(());
    }
    let keys: Vec<&str> = updates.keys().map(String::as_str).collect();
    mutate_in(txn, session_id, &keys, false, |variables| {
        for (key, value) in updates {
            variables.insert(key.clone(), value.clone());
        }
        ((), true)
    })
    .await
}

/// Python's `_mutate_variables` in the caller's transaction. `mutator` sees the stored `keys`
/// and the two selection keys, over their defaults when `apply_defaults`, and returns its
/// result and whether to write. A write that holds any other key is refused.
///
/// It takes the session's variable lock before it reads, so a second call for the session
/// waits for the first transaction to end and then reads what that one committed.
pub async fn mutate_in<T>(
    txn: &Transaction<'_>,
    session_id: Uuid,
    keys: &[&str],
    apply_defaults: bool,
    mutator: impl FnOnce(&mut Map<String, Value>) -> (T, bool),
) -> Result<T, SessionVariableError> {
    txn.acquire_lock(&SessionVariableMutation { session_id })
        .await?;
    mutate_locked_in(txn, session_id, keys, apply_defaults, mutator).await
}

/// Mutate variables with the session variable advisory lock already held.
pub async fn mutate_locked_in<T>(
    txn: &Transaction<'_>,
    session_id: Uuid,
    keys: &[&str],
    apply_defaults: bool,
    mutator: impl FnOnce(&mut Map<String, Value>) -> (T, bool),
) -> Result<T, SessionVariableError> {
    // Python sorts the declared keys with the two selection keys it always adds.
    let mut scope: Vec<String> = keys
        .iter()
        .chain(&[ACTIVE_TASK_ID, TASK_SELECTION_HISTORY])
        .map(|key| key.replace('\0', "\u{FFFD}"))
        .collect();
    scope.sort_unstable();
    scope.dedup();
    let row = txn.query_opt(SELECT_SCOPED, &[&scope, &session_id]).await?;
    let exists = row.is_some();
    let mut variables = match row {
        Some(row) => match serde_json::from_str(&row.get::<_, String>(0))? {
            Value::Object(map) => map,
            _ => Map::new(),
        },
        None => Map::new(),
    };
    let previous_task_id = present(&variables, ACTIVE_TASK_ID);
    let previous_history = present(&variables, TASK_SELECTION_HISTORY);
    let defaults = if apply_defaults {
        load_defaults(txn, session_id).await?
    } else {
        Map::new()
    };
    for key in &scope {
        if let Some(value) = defaults.get(key)
            && !variables.contains_key(key)
        {
            variables.insert(key.clone(), value.clone());
        }
    }

    let (result, changed) = mutator(&mut variables);
    if !changed {
        return Ok(result);
    }

    let now: String = txn.query_one(SELECT_NOW, &[]).await?.get(0);
    match previous_history {
        Some(history) => variables.insert(TASK_SELECTION_HISTORY.to_string(), history),
        None => variables.remove(TASK_SELECTION_HISTORY),
    };
    record_task_selection(&mut variables, previous_task_id, &now);
    let undeclared: Vec<String> = variables
        .keys()
        .filter(|key| !scope.contains(&key.replace('\0', "\u{FFFD}")))
        .cloned()
        .collect();
    if !undeclared.is_empty() {
        return Err(SessionVariableError::Undeclared(undeclared));
    }

    let encoded = sanitize(Value::Object(variables)).to_string();
    let encoded_defaults = sanitize(Value::Object(defaults)).to_string();
    if exists {
        txn.execute(
            UPDATE_SCOPED,
            &[&encoded_defaults, &scope, &encoded, &now, &session_id],
        )
        .await?;
    } else {
        txn.execute(
            INSERT_ROW,
            &[&session_id, &encoded_defaults, &scope, &encoded, &now],
        )
        .await?;
    }
    Ok(result)
}

/// Python's `variables.get(key)`: a missing key and a JSON null are both `None`.
fn present(variables: &Map<String, Value>, key: &str) -> Option<Value> {
    variables.get(key).filter(|value| !value.is_null()).cloned()
}

/// `SessionVariableDefaultManager.get_defaults_map`: globals first, so a
/// project default replaces the global one of its name.
pub async fn load_defaults(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Map<String, Value>, SessionVariableError> {
    Ok(decode_defaults(
        txn.query(SELECT_DEFAULTS, &[&session_id]).await?,
    )?)
}

/// The defaults in the rows of [`SELECT_DEFAULTS`], for a read outside a transaction.
pub fn decode_defaults(
    rows: Vec<tokio_postgres::Row>,
) -> Result<Map<String, Value>, serde_json::Error> {
    let mut decoded = Vec::with_capacity(rows.len());
    for row in rows {
        let value = match row.get::<_, Option<String>>(1) {
            Some(text) => decode_default_value(serde_json::from_str(&text)?),
            None => Value::Null,
        };
        decoded.push((!row.get::<_, bool>(2), row.get::<_, String>(0), value));
    }
    // A stable sort keeps the name order within each scope, as Python's does.
    decoded.sort_by_key(|(project, _, _)| *project);
    Ok(decoded
        .into_iter()
        .map(|(_, name, value)| (name, value))
        .collect())
}

/// `_decode_default_value`: a stored string that opens with `[` or `{` and
/// parses as JSON is that JSON.
pub fn decode_default_value(value: Value) -> Value {
    if let Value::String(text) = &value
        && (text.starts_with('[') || text.starts_with('{'))
        && let Ok(parsed) = serde_json::from_str(text)
    {
        return parsed;
    }
    value
}

/// `task_claim_state.record_task_selection`: a changed selection, or a
/// selection with no history yet, appends one entry stamped `epoch`.
fn record_task_selection(
    variables: &mut Map<String, Value>,
    previous_task_id: Option<Value>,
    epoch: &str,
) {
    let task_id = present(variables, ACTIVE_TASK_ID);
    if task_id == previous_task_id
        && (variables.contains_key(TASK_SELECTION_HISTORY) || task_id.is_none())
    {
        return;
    }
    let mut history = match variables.get(TASK_SELECTION_HISTORY) {
        Some(Value::Array(history)) => history.clone(),
        _ => Vec::new(),
    };
    let mut selection = Map::new();
    selection.insert("task_id".to_string(), task_id.unwrap_or(Value::Null));
    selection.insert("epoch".to_string(), Value::String(epoch.to_string()));
    history.push(Value::Object(selection));
    variables.insert(TASK_SELECTION_HISTORY.to_string(), Value::Array(history));
}

/// `_sanitize_variables_payload`: PostgreSQL's jsonb refuses NUL, so every
/// NUL in a string or key becomes U+FFFD.
fn sanitize(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace('\0', "\u{FFFD}")),
        Value::Array(items) => Value::Array(items.into_iter().map(sanitize).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key.replace('\0', "\u{FFFD}"), sanitize(item)))
                .collect(),
        ),
        other => other,
    }
}
