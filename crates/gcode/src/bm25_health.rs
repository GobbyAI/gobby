use postgres::Client;
use serde::{Deserialize, Serialize};

use crate::postgres_errors;

pub(crate) mod repair;
#[cfg(test)]
mod repair_tests;

pub const REPAIR_COMMAND: &str = "gobby postgres repair-code-index";
pub const REQUIRED_INDEXES: [&str; 2] = [
    "public.code_symbols_search_bm25",
    "public.code_content_search_bm25",
];

const CORRUPTION_SQLSTATES: [&str; 3] = ["XX000", "XX001", "XX002"];

#[derive(Debug, Serialize, Deserialize)]
pub struct Bm25Health {
    pub healthy: bool,
    pub repair_command: String,
    pub indexes: Vec<Bm25IndexHealth>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Bm25IndexHealth {
    pub name: String,
    pub state: String,
    pub repaired: bool,
    pub checks: Vec<Bm25IndexCheck>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Bm25IndexCheck {
    pub name: String,
    pub passed: bool,
    pub details: Option<String>,
}

/// Verify every required BM25 index in the connection's current schema, without mutating
/// it. A failure to read that schema yields the unavailable status.
pub fn verify(conn: &mut Client) -> Bm25Health {
    verify_checked(conn).unwrap_or_else(|error| unavailable(&postgres_errors::message(&error)))
}

/// [`verify`], returning the schema lookup's error (`verify_bm25_indexes`,
/// src/gobby/code_index/bm25_health.py:49-51 and :240-245).
pub(crate) fn verify_checked(conn: &mut Client) -> Result<Bm25Health, postgres::Error> {
    let schema = conn
        .query_one("SELECT current_schema()", &[])?
        .get::<_, Option<String>>(0)
        .filter(|schema| !schema.is_empty())
        .unwrap_or_else(|| "public".to_string());
    let indexes = REQUIRED_INDEXES
        .into_iter()
        .map(|required| {
            let index = required
                .rsplit_once('.')
                .map_or(required, |(_, index)| index);
            verify_index(conn, &format!("{schema}.{index}"))
        })
        .collect::<Vec<_>>();
    Ok(Bm25Health {
        healthy: indexes.iter().all(|index| index.state == "healthy"),
        repair_command: REPAIR_COMMAND.to_string(),
        indexes,
    })
}

/// The stable degraded payload when PostgreSQL cannot be inspected
/// (`unavailable_bm25_status`, src/gobby/code_index/bm25_health.py:42-46).
pub fn unavailable(error: &str) -> Bm25Health {
    let indexes = REQUIRED_INDEXES
        .into_iter()
        .map(|name| index_health(name, "error", Some(error.to_string())))
        .collect::<Vec<_>>();
    Bm25Health {
        healthy: false,
        repair_command: REPAIR_COMMAND.to_string(),
        indexes,
    }
}

impl Bm25Health {
    pub fn render_text(&self) -> String {
        let mut lines = vec![format!(
            "  BM25:     {}",
            if self.healthy { "healthy" } else { "degraded" }
        )];
        for index in &self.indexes {
            lines.push(format!("    {}: {}", index.name, index.state));
            if let Some(error) = &index.error {
                lines.push(format!("      Error: {error}"));
            }
        }
        if !self.healthy {
            lines.push(format!("    Repair: {}", self.repair_command));
        }
        lines.join("\n")
    }
}

fn verify_index(conn: &mut Client, name: &str) -> Bm25IndexHealth {
    let exists = conn
        .query_one("SELECT to_regclass($1::TEXT)::TEXT", &[&name])
        .and_then(|row| row.try_get::<_, Option<String>>(0));
    match exists {
        Ok(None) => {
            return index_health(
                name,
                "missing",
                Some("required BM25 index is missing; run PostgreSQL setup/migrations".into()),
            );
        }
        Err(error) => return verification_error(name, &error),
        Ok(Some(_)) => {}
    }

    match conn.query(
        "SELECT check_name, passed, details
         FROM pdb.verify_index($1::TEXT::regclass, on_error_stop => true)",
        &[&name],
    ) {
        Ok(rows) => {
            let checks = rows
                .into_iter()
                .map(|row| Bm25IndexCheck {
                    name: row.get("check_name"),
                    passed: row.get("passed"),
                    details: row.get("details"),
                })
                .collect::<Vec<_>>();
            if checks.is_empty() {
                return index_health(
                    name,
                    "error",
                    Some("pdb.verify_index returned no verification checks".into()),
                );
            }
            let healthy = checks.iter().all(|check| check.passed);
            let error = (!healthy).then(|| {
                checks
                    .iter()
                    .filter(|check| !check.passed)
                    .map(|check| check.details.as_deref().unwrap_or(&check.name))
                    .collect::<Vec<_>>()
                    .join("; ")
            });
            Bm25IndexHealth {
                name: name.to_string(),
                state: if healthy { "healthy" } else { "damaged" }.to_string(),
                repaired: false,
                checks,
                error,
            }
        }
        Err(error) => verification_error(name, &error),
    }
}

fn verification_error(name: &str, error: &postgres::Error) -> Bm25IndexHealth {
    let state = if error
        .code()
        .is_some_and(|code| CORRUPTION_SQLSTATES.contains(&code.code()))
    {
        "damaged"
    } else {
        "error"
    };
    index_health(name, state, Some(postgres_errors::message(error)))
}

fn index_health(name: &str, state: &'static str, error: Option<String>) -> Bm25IndexHealth {
    Bm25IndexHealth {
        name: name.to_string(),
        state: state.to_string(),
        repaired: false,
        checks: Vec::new(),
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degraded_text_includes_repair_command_and_error() {
        let health = Bm25Health {
            healthy: false,
            repair_command: REPAIR_COMMAND.to_string(),
            indexes: vec![index_health(
                REQUIRED_INDEXES[0],
                "damaged",
                Some("invalid chunk style tag: 254".into()),
            )],
        };

        let text = health.render_text();
        assert!(text.contains("invalid chunk style tag: 254"));
        assert!(text.contains(REPAIR_COMMAND));
    }
}
