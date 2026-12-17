//! Dormant writers for decoded landed workflow files.

use std::collections::BTreeSet;

use gobby_core::{domain_error::DomainError, postgres_pool::Pool};
use serde_json::Value;

use crate::http::RegexExtractor;

/// Import an agent into its exact landed scope.
pub async fn upsert_landed_agent(
    _pool: &Pool,
    _project_id: Option<&str>,
    _body: Value,
) -> Result<(), DomainError> {
    Ok(())
}

/// Import a session variable default into its exact landed scope.
pub async fn upsert_landed_variable(
    _pool: &Pool,
    _project_id: Option<&str>,
    _body: Value,
) -> Result<(), DomainError> {
    Ok(())
}

/// Import a single rule or one grouped file atomically.
pub async fn upsert_landed_rule_file(
    _pool: &Pool,
    _project_id: Option<&str>,
    _body: Value,
    _extract: RegexExtractor,
) -> Result<(), DomainError> {
    Ok(())
}

/// Retire project agent rows absent from an authoritative file inventory.
pub async fn retire_landed_agents(
    _pool: &Pool,
    _project_id: &str,
    _on_disk: &BTreeSet<String>,
) -> Result<u64, DomainError> {
    Ok(0)
}

/// Retire project variable rows absent from an authoritative file inventory.
pub async fn retire_landed_variables(
    _pool: &Pool,
    _project_id: &str,
    _on_disk: &BTreeSet<String>,
) -> Result<u64, DomainError> {
    Ok(0)
}

/// Retire project rule rows absent from an authoritative file inventory.
pub async fn retire_landed_rules(
    _pool: &Pool,
    _project_id: &str,
    _on_disk: &BTreeSet<String>,
) -> Result<u64, DomainError> {
    Ok(0)
}
