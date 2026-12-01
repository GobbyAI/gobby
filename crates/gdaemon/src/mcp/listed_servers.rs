//! Python's all-native list discovery observation.

use std::collections::BTreeSet;

use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const LISTED: &str = "listed_servers";
const ACTIVE: &str = "active_task_id";
const HISTORY: &str = "task_selection_history";

pub(super) async fn append(
    pool: &Pool,
    session_id: Uuid,
    server: &str,
) -> Result<(), SessionVariableError> {
    let lock = SessionVariableMutation { session_id };
    pool.transaction(Some(&lock), async |txn| {
        let rows = txn
            .query(
                "SELECT name, default_value::text FROM session_variable_defaults \
                 WHERE deleted_at IS NULL AND enabled = TRUE AND \
                 (project_id IS NULL OR project_id = (SELECT project_id FROM sessions WHERE id = $1)) \
                 ORDER BY project_id IS NOT NULL, name",
                &[&session_id],
            )
            .await?;
        let mut defaults = Map::new();
        for row in rows {
            let value = row.get::<_, Option<String>>(1);
            let value = value
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()?
                .unwrap_or(Value::Null);
            let value = value
                .as_str()
                .filter(|text| text.starts_with(['[', '{']))
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or(value);
            defaults.insert(row.get(0), value);
        }
        let row = txn
            .query_opt(
                "SELECT variables::text FROM session_variables WHERE session_id = $1",
                &[&session_id],
            )
            .await?;
        let prior = row
            .and_then(|row| row.get::<_, Option<String>>(0))
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()?
            .unwrap_or(Value::Null);
        let now: String = txn
            .query_one(
                "SELECT to_char(t, 'YYYY-MM-DD\"T\"HH24:MI:SS') || \
                 CASE WHEN to_char(t, 'US') = '000000' THEN '' ELSE '.' || to_char(t, 'US') END \
                 || '+00:00' FROM (SELECT clock_timestamp() AT TIME ZONE 'UTC' AS t) AS clock",
                &[],
            )
            .await?
            .get(0);
        let listed = prior.get(LISTED).or_else(|| defaults.get(LISTED));
        let mut names: BTreeSet<_> = listed
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        names.insert(server);

        let previous_task = prior.get(ACTIVE).filter(|value| !value.is_null());
        let mut scoped = Map::new();
        scoped.insert(LISTED.to_owned(), json!(names));
        if let Some(active) = prior.get(ACTIVE).or_else(|| defaults.get(ACTIVE)) {
            scoped.insert(ACTIVE.to_owned(), active.clone());
        }
        let selected_task = scoped.get(ACTIVE).filter(|value| !value.is_null());
        let previous_history = prior.get(HISTORY).filter(|value| !value.is_null());
        if previous_task != selected_task || (previous_history.is_none() && selected_task.is_some()) {
            let mut history = previous_history.and_then(Value::as_array).cloned().unwrap_or_default();
            history.push(json!({"task_id": selected_task, "epoch": now}));
            scoped.insert(HISTORY.to_owned(), Value::Array(history));
        } else if let Some(history) = previous_history {
            scoped.insert(HISTORY.to_owned(), history.clone());
        }

        let scope = [LISTED, ACTIVE, HISTORY];
        let defaults = sanitize(Value::Object(defaults)).to_string();
        let scoped = sanitize(Value::Object(scoped)).to_string();
        txn.execute(
            "INSERT INTO session_variables (session_id, variables, updated_at) \
             VALUES ($1, ($2::text::jsonb - $3::text[]) || $4::text::jsonb, $5::text::timestamptz) \
             ON CONFLICT (session_id) DO UPDATE SET variables = \
             (($2::text::jsonb || CASE WHEN jsonb_typeof(session_variables.variables) = 'object' \
             THEN session_variables.variables ELSE '{}'::jsonb END) - $3::text[]) || $4::text::jsonb, \
             updated_at = EXCLUDED.updated_at",
            &[&session_id, &defaults, &&scope[..], &scoped, &now],
        )
        .await?;
        Ok(())
    })
    .await
}

fn sanitize(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace('\0', "\u{fffd}")),
        Value::Array(items) => Value::Array(items.into_iter().map(sanitize).collect()),
        Value::Object(items) => Value::Object(
            items
                .into_iter()
                .map(|(key, value)| (key.replace('\0', "\u{fffd}"), sanitize(value)))
                .collect(),
        ),
        other => other,
    }
}
