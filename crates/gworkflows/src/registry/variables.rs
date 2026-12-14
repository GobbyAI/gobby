//! Wire projections and mutation admission for variable definitions.

use gobby_core::json::{Json, PYTHON, Style, dumps};
#[cfg(feature = "test-support")]
use gobby_core::postgres_pool::{Pool, TransactionError};
#[cfg(feature = "test-support")]
use gobby_sessions::variables::{RESERVED, RESERVED_PREFIXES};
use gobby_templates::rule_digest::compute_definition_hash;
use gobby_templates::sync::variables::EmbeddedVariableTemplate;
#[cfg(feature = "test-support")]
use serde::de::DeserializeOwned;
#[cfg(feature = "test-support")]
use serde_json::Map;
use serde_json::{Value, json};

#[cfg(feature = "test-support")]
use super::variable_store::{self, VariableUpdate};
use super::variable_store::{DefinitionRow, StoreError};

#[cfg(feature = "test-support")]
enum Failure {
    Invalid(&'static str),
    EmptyUpdate,
    Reserved(String),
    MissingTemplate(String),
    Store(StoreError),
}

#[cfg(feature = "test-support")]
impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

#[cfg(feature = "test-support")]
impl From<TransactionError> for Failure {
    fn from(error: TransactionError) -> Self {
        Self::Store(error.into())
    }
}

#[cfg(feature = "test-support")]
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
            Self::MissingTemplate(name) => (404, format!("No bundled template found for '{name}'")),
            Self::Store(error) => {
                tracing::debug!(?error, "variable definition transaction failed");
                (500, "Internal server error".into())
            }
        }
    }
}

#[cfg(feature = "test-support")]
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

#[cfg(feature = "test-support")]
fn fields(body: Value) -> Result<Map<String, Value>, Failure> {
    match body {
        Value::Object(fields) => Ok(fields),
        _ => Err(Failure::Invalid("body")),
    }
}

#[cfg(feature = "test-support")]
fn take<T: DeserializeOwned>(
    fields: &mut Map<String, Value>,
    field: &'static str,
) -> Result<Option<T>, Failure> {
    fields
        .remove(field)
        .map(|value| serde_json::from_value(value).map_err(|_| Failure::Invalid(field)))
        .transpose()
}

#[cfg(feature = "test-support")]
fn update_body(body: Value) -> Result<VariableUpdate, Failure> {
    let mut fields = fields(body)?;
    Ok(VariableUpdate {
        value: fields.remove("value"),
        description: take(&mut fields, "description")?,
        enabled: take(&mut fields, "enabled")?,
        tags: take(&mut fields, "tags")?,
    })
}

#[cfg(feature = "test-support")]
async fn update(pool: &Pool, selector: &str, body: Value) -> Result<DefinitionRow, Failure> {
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

fn definition(row: &DefinitionRow) -> Value {
    let variable = &row.variable;
    let mut fields = variable.summary();
    let body = json!({"description": variable.description, "value": variable.value, "variable": variable.name});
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

pub(super) fn annotate_definitions<'a>(
    rows: impl IntoIterator<Item = &'a DefinitionRow>,
    lookup: fn(&str) -> Option<EmbeddedVariableTemplate>,
) -> Result<Value, StoreError> {
    let variables = rows
        .into_iter()
        .map(|row| {
            let mut fields = definition(row);
            let mut has_update = false;
            if let Some(template) = lookup(&row.variable.name) {
                let body = fields["definition_json"]
                    .as_str()
                    .ok_or(StoreError::InvalidJson)?;
                has_update = compute_definition_hash(body)? != template.definition_hash;
            }
            fields["has_template_update"] = json!(has_update);
            Ok(fields)
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok(json!({"status": "success", "count": variables.len(), "variables": variables}))
}

#[cfg(feature = "test-support")]
pub mod test_support {
    //! Direct access to variable contracts for the isolated replay harness.
    use super::*;

    fn reply(result: Result<DefinitionRow, Failure>, selector: &str) -> (u16, Value) {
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

    /// Exercise toggle before binding the HTTP route.
    pub async fn toggle_variable(pool: &Pool, selector: &str) -> (u16, Value) {
        let result = pool
            .transaction(None, async |txn| {
                let row = variable_store::lock_by_ref(txn, selector).await?;
                let update = VariableUpdate {
                    enabled: Some(Some(!row.enabled)),
                    ..VariableUpdate::default()
                };
                Ok(variable_store::update_locked(txn, &row.id, &update).await?)
            })
            .await;
        reply(result, selector)
    }

    /// Exercise soft delete before binding the HTTP route.
    pub async fn delete_variable(pool: &Pool, selector: &str) -> (u16, Value) {
        let result = pool
            .transaction(None, async |txn| {
                let row = variable_store::lock_by_ref(txn, selector).await?;
                variable_store::delete_locked(txn, &row.id).await
            })
            .await;
        match result {
            Ok(()) => (200, json!({"status": "success", "deleted": true})),
            Err(error) => {
                let (status, detail) = Failure::from(error).detail(selector);
                (status, json!({"detail": detail}))
            }
        }
    }

    /// Exercise template restore before binding the HTTP route.
    pub async fn restore_variable(
        pool: &Pool,
        selector: &str,
        lookup: fn(&str) -> Option<EmbeddedVariableTemplate>,
    ) -> (u16, Value) {
        let result = pool
            .transaction(None, async |txn| {
                let row = variable_store::lock_by_ref(txn, selector).await?;
                let template = lookup(&row.name).ok_or(Failure::MissingTemplate(row.name))?;
                let update = VariableUpdate {
                    value: Some(template.default_value),
                    description: Some(template.description),
                    ..VariableUpdate::default()
                };
                Ok(variable_store::update_locked(txn, &row.id, &update).await?)
            })
            .await;
        reply(result, selector)
    }

    /// Exercise template annotation before binding the HTTP list route.
    pub async fn list_variable_definitions(
        pool: &Pool,
        project: Option<&str>,
        enabled: Option<bool>,
        include_deleted: bool,
        lookup: fn(&str) -> Option<EmbeddedVariableTemplate>,
    ) -> (u16, Value) {
        let rows = pool
            .transaction(None, async |txn| {
                variable_store::list_definitions(txn, project, enabled, include_deleted).await
            })
            .await;
        match rows.and_then(|rows| annotate_definitions(&rows, lookup)) {
            Ok(body) => (200, body),
            Err(error) => {
                let (status, detail) = Failure::from(error).detail("");
                (status, json!({"detail": detail}))
            }
        }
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
