//! Definition rows consumed by session activation.

use std::fmt;

use gobby_core::postgres_pool::Transaction;
use gobby_workflows::matching::selectors::{RuleFacts, SkillFacts};
use serde_json::{Map, Value};
use uuid::Uuid;

pub struct ActivationRows {
    pub defaults: Map<String, Value>,
}

impl ActivationRows {
    pub fn rules(&self) -> Vec<RuleFacts<'_>> {
        Vec::new()
    }

    pub fn skills(&self) -> Vec<SkillFacts<'_>> {
        Vec::new()
    }

    pub fn variables(&self) -> Vec<RuleFacts<'_>> {
        Vec::new()
    }
}

#[derive(Debug)]
pub enum ActivationReadError {
    Database,
    Json,
    MalformedSkillRow { skill: String },
}

impl fmt::Display for ActivationReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database => formatter.write_str("activation row query failed"),
            Self::Json => formatter.write_str("activation row JSON could not be decoded"),
            Self::MalformedSkillRow { skill } => {
                write!(formatter, "malformed skill row for {skill}")
            }
        }
    }
}

impl std::error::Error for ActivationReadError {}

pub async fn read_activation_rows(
    _txn: &Transaction<'_>,
    _session_id: Uuid,
) -> Result<ActivationRows, ActivationReadError> {
    Ok(ActivationRows {
        defaults: Map::new(),
    })
}
