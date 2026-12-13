//! Wire projections and mutation admission for variable definitions.

use gobby_core::json::{Json, PYTHON, Style, dumps};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::variables::{RESERVED, RESERVED_PREFIXES};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::variable_store::{self, StoreError, VariableRow, VariableUpdate};

enum Failure {
    Invalid(&'static str),
    EmptyUpdate,
    Reserved(String),
    Store(StoreError),
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<TransactionError> for Failure {
    fn from(error: TransactionError) -> Self {
        Self::Store(error.into())
    }
}

impl Failure {
    fn detail(self, selector: &str) -> (u16, String) {
        match self {
            Self::Invalid(field) => (422, format!("Invalid variable field '{field}'")),
            Self::EmptyUpdate => (400, "No fields to update".into()),
            Self::Reserved(name) => (
                400,
                format!(
                    "Variable '{name}' is a reserved runtime name and cannot be authored as a definition. Choose a different name."
                ),
            ),
            Self::Store(StoreError::Conflict) => (
                409,
                format!("Session variable default '{selector}' already exists in global"),
            ),
            Self::Store(StoreError::NotFound) => (
                404,
                format!("Session variable default {selector} not found"),
            ),
            Self::Store(error) => {
                tracing::debug!(?error, "variable definition transaction failed");
                (500, "Internal server error".into())
            }
        }
    }
}

fn check_name(name: &str) -> Result<(), Failure> {
    if RESERVED.contains(&name)
        || RESERVED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(*prefix))
    {
        return Err(Failure::Reserved(name.into()));
    }
    Ok(())
}

fn fields(body: Value) -> Result<Map<String, Value>, Failure> {
    match body {
        Value::Object(fields) => Ok(fields),
        _ => Err(Failure::Invalid("body")),
    }
}

fn take<T: DeserializeOwned>(
    fields: &mut Map<String, Value>,
    field: &'static str,
) -> Result<Option<T>, Failure> {
    fields
        .remove(field)
        .map(|value| serde_json::from_value(value).map_err(|_| Failure::Invalid(field)))
        .transpose()
}

fn update_body(body: Value) -> Result<VariableUpdate, Failure> {
    let mut fields = fields(body)?;
    Ok(VariableUpdate {
        value: fields.remove("value"),
        description: take(&mut fields, "description")?,
        enabled: take(&mut fields, "enabled")?,
        tags: take(&mut fields, "tags")?,
    })
}

async fn update(pool: &Pool, selector: &str, body: Value) -> Result<VariableRow, Failure> {
    let update = update_body(body)?;
    pool.transaction(None, async |txn| {
        let row = variable_store::lock_by_ref(txn, selector).await?;
        check_name(&row.name)?;
        if update.is_empty() {
            return Err(Failure::EmptyUpdate);
        }
        Ok(variable_store::update_locked(txn, &row.id, &update).await?)
    })
    .await
}

fn summary(row: &VariableRow) -> Map<String, Value> {
    Map::from_iter([
        ("id".into(), json!(row.id)),
        ("name".into(), json!(row.name)),
        ("variable".into(), json!(row.name)),
        ("value".into(), row.value.clone()),
        ("description".into(), json!(row.description)),
        ("enabled".into(), Value::Bool(row.enabled)),
        ("source".into(), json!(row.source)),
        ("tags".into(), json!(row.tags)),
        ("project_id".into(), json!(row.project_id)),
    ])
}

fn definition(row: &VariableRow) -> Value {
    let mut fields = summary(row);
    let body = json!({"description": row.description, "value": row.value, "variable": row.name});
    let style = Style {
        sort_keys: true,
        ..PYTHON
    };
    let body = dumps(&Json::from(&body), style).unwrap_or_else(|_| body.to_string());
    fields.insert("kind".into(), json!("variable"));
    fields.insert("created_at".into(), json!(row.created_at));
    fields.insert("updated_at".into(), json!(row.updated_at));
    fields.insert("deleted_at".into(), json!(row.deleted_at));
    fields.insert("definition_json".into(), Value::String(body));
    Value::Object(fields)
}

pub mod test_support {
    //! Direct access to mutation contracts for the isolated replay harness.
    use super::*;

    fn reply(result: Result<VariableRow, Failure>, selector: &str) -> (u16, Value) {
        match result {
            Ok(row) => (
                200,
                json!({"status": "success", "variable": definition(&row)}),
            ),
            Err(error) => {
                let (status, detail) = error.detail(selector);
                (status, json!({"detail": detail}))
            }
        }
    }

    /// Exercise field presence and reserved-name admission without binding S10.
    pub async fn update_variable(pool: &Pool, selector: &str, body: Value) -> (u16, Value) {
        reply(update(pool, selector, body).await, selector)
    }

    /// Exercise tombstone cleanup and publication without binding S16.
    pub async fn replace_variable(pool: &Pool, name: &str, value: &Value) -> (u16, Value) {
        if let Err(error) = check_name(name) {
            return reply(Err(error), name);
        }
        let result = pool
            .transaction(None, async |txn| {
                variable_store::replace(txn, name, value).await
            })
            .await;
        reply(result.map_err(Failure::from), name)
    }
}
