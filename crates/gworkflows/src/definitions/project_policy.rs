//! A read-only policy snapshot from installed rule definitions and their provenance.

use std::collections::{BTreeMap, BTreeSet};

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::condition::value::{Value as PyValue, py_eq};
use crate::registry::rule_store::{RuleRow, list_live};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstalledProjectPolicyError {
    Unavailable,
    InvalidPolicy,
}

/// Read live project and global rule definitions, including disabled provenance.
pub async fn read_installed_project_policy(
    pool: &Pool,
    project_id: Option<Uuid>,
) -> Result<Map<String, Value>, InstalledProjectPolicyError> {
    pool.read_snapshot(async |tx| {
        Ok::<_, TransactionError>(read_installed_project_policy_in(tx, project_id).await)
    })
    .await
    .map_err(|_| InstalledProjectPolicyError::Unavailable)?
}

/// Read installed policy inside a caller's admission transaction.
pub async fn read_installed_project_policy_in(
    tx: &Transaction<'_>,
    project_id: Option<Uuid>,
) -> Result<Map<String, Value>, InstalledProjectPolicyError> {
    let project = project_id.map(|id| id.to_string());
    let rows = list_live(tx, project.as_deref(), None, None)
        .await
        .map_err(|_| InstalledProjectPolicyError::Unavailable)?;
    installed_policy(&rows, project.as_deref())
}

fn installed_policy(
    rows: &[RuleRow],
    project: Option<&str>,
) -> Result<Map<String, Value>, InstalledProjectPolicyError> {
    use InstalledProjectPolicyError::InvalidPolicy;

    let mut installed_names = BTreeSet::new();
    let mut effective: BTreeMap<&str, (&RuleRow, Vec<Value>)> = BTreeMap::new();
    for row in rows {
        let values = policy_values(row.definition.as_deref())?;
        if !values.is_empty() {
            if row.source != "installed" {
                return Err(InvalidPolicy);
            }
            installed_names.insert(row.name.as_str());
        }

        // Select before filtering enabled state, so a disabled project override
        // still displaces a same-name global rule.
        let scope = row.project_id.as_deref();
        if scope == project {
            effective.insert(row.name.as_str(), (row, values));
        } else if scope.is_none() {
            effective.entry(row.name.as_str()).or_insert((row, values));
        }
    }
    if rows
        .iter()
        .any(|row| row.source != "installed" && installed_names.contains(row.name.as_str()))
    {
        return Err(InvalidPolicy);
    }

    let mut values = effective
        .into_values()
        .filter(|(row, _)| row.enabled)
        .flat_map(|(_, values)| values);
    let Some(first) = values.next() else {
        return Ok(Map::new());
    };
    for value in values {
        // Python compares full policy dictionaries, including equivalent numeric types.
        if value != first {
            let left = PyValue::from_json(&first).map_err(|_| InvalidPolicy)?;
            let right = PyValue::from_json(&value).map_err(|_| InvalidPolicy)?;
            if !py_eq(&left, &right).map_err(|_| InvalidPolicy)? {
                return Err(InvalidPolicy);
            }
        }
    }
    let Value::Object(policy) = first else {
        return Err(InvalidPolicy);
    };
    if policy.get("security_paths").is_some_and(|paths| {
        !paths
            .as_array()
            .is_some_and(|paths| paths.iter().all(Value::is_string))
    }) {
        return Err(InvalidPolicy);
    }
    Ok(policy)
}

fn policy_values(body: Option<&str>) -> Result<Vec<Value>, InstalledProjectPolicyError> {
    use InstalledProjectPolicyError::InvalidPolicy;

    let body = body
        .map(serde_json::from_str::<Value>)
        .transpose()
        .map_err(|_| InvalidPolicy)?;
    let effects = match body.as_ref().and_then(|body| body.get("effects")) {
        Some(Value::Array(effects)) => effects,
        None | Some(Value::Object(_) | Value::String(_)) => return Ok(Vec::new()),
        Some(_) => return Err(InvalidPolicy),
    };
    Ok(effects
        .iter()
        .filter(|effect| {
            effect.get("type").and_then(Value::as_str) == Some("set_variable")
                && effect.get("variable").and_then(Value::as_str) == Some("project_policy")
        })
        .map(|effect| effect.get("value").cloned().unwrap_or(Value::Null))
        .collect())
}
