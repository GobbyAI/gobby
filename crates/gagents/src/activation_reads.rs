//! Definition rows consumed by session activation.

use std::fmt;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableError, load_defaults};
use gobby_workflows::definitions::decode_tags;
use gobby_workflows::matching::selectors::{RuleFacts, SkillFacts};
use serde_json::{Map, Value};
use tokio_postgres::Row;
use uuid::Uuid;

const RULE_ROWS: &str = "SELECT name, source, tags::text, definition_json::text \
    FROM rule_definitions WHERE enabled AND deleted_at IS NULL ORDER BY name";
const SKILL_ROWS: &str = "SELECT name, source_type, allowed_tools::text, metadata::text \
    FROM skills WHERE project_id IS NULL AND deleted_at IS NULL ORDER BY name LIMIT 50";
const VARIABLE_ROWS: &str = "SELECT name, source, tags::text, NULL::text \
    FROM session_variable_defaults WHERE enabled AND deleted_at IS NULL \
    AND (project_id IS NULL OR project_id = (SELECT project_id FROM sessions WHERE id = $1)) \
    ORDER BY name";

struct RuleRow {
    name: String,
    source: String,
    tags: Vec<String>,
    definition: Value,
}

impl RuleRow {
    fn decode(row: Row) -> Result<Self, ActivationReadError> {
        let tags: Option<String> = row.try_get(2)?;
        if let Some(text) = tags.as_deref() {
            // The shared decoder treats parse failures as empty tags. Detect an
            // unrepresentable stored JSON value before applying that fallback.
            serde_json::from_str::<Value>(text)?;
        }
        let definition = match row.try_get::<_, Option<&str>>(3)? {
            Some(text) => decode_definition(text)?,
            None => Value::Null,
        };
        Ok(Self {
            name: row.try_get(0)?,
            source: row.try_get(1)?,
            tags: decode_tags(tags),
            definition,
        })
    }

    fn facts(&self) -> RuleFacts<'_> {
        RuleFacts {
            name: &self.name,
            source: &self.source,
            tags: &self.tags,
            definition: &self.definition,
        }
    }
}

pub(crate) struct SkillRow {
    name: String,
    source_type: String,
    metadata: Value,
}

impl SkillRow {
    fn decode(row: Row) -> Result<Self, ActivationReadError> {
        let name: String = row.try_get(0)?;
        let source_type: Option<String> = row.try_get(1)?;
        decode_skill_json(row.try_get(2)?, &name)?;
        let metadata = decode_skill_json(row.try_get(3)?, &name)?;
        Ok(Self {
            name,
            source_type: source_type.unwrap_or_default(),
            metadata,
        })
    }

    pub(crate) fn facts(&self) -> SkillFacts<'_> {
        SkillFacts {
            name: &self.name,
            source_type: &self.source_type,
            metadata: &self.metadata,
        }
    }
}

pub struct ActivationRows {
    rules: Vec<RuleRow>,
    skills: Vec<SkillRow>,
    variables: Vec<RuleRow>,
    pub defaults: Map<String, Value>,
}

impl ActivationRows {
    pub fn rules(&self) -> Vec<RuleFacts<'_>> {
        self.rules.iter().map(RuleRow::facts).collect()
    }

    pub fn skills(&self) -> Vec<SkillFacts<'_>> {
        self.skills.iter().map(SkillRow::facts).collect()
    }

    pub fn variables(&self) -> Vec<RuleFacts<'_>> {
        self.variables.iter().map(RuleRow::facts).collect()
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

impl From<TransactionError> for ActivationReadError {
    fn from(_: TransactionError) -> Self {
        Self::Database
    }
}

impl From<tokio_postgres::Error> for ActivationReadError {
    fn from(_: tokio_postgres::Error) -> Self {
        Self::Database
    }
}

impl From<serde_json::Error> for ActivationReadError {
    fn from(_: serde_json::Error) -> Self {
        Self::Json
    }
}

pub async fn read_activation_rows(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<ActivationRows, ActivationReadError> {
    let rules = txn
        .query(RULE_ROWS, &[])
        .await?
        .into_iter()
        .map(RuleRow::decode)
        .collect::<Result<_, _>>()?;
    let skills = read_activation_skills(txn).await?;
    let variables = txn
        .query(VARIABLE_ROWS, &[&session_id])
        .await?
        .into_iter()
        .map(RuleRow::decode)
        .collect::<Result<_, _>>()?;
    let defaults = load_defaults(txn, session_id)
        .await
        .map_err(|error| match error {
            SessionVariableError::Decode(_) => ActivationReadError::Json,
            _ => ActivationReadError::Database,
        })?;
    Ok(ActivationRows {
        rules,
        skills,
        variables,
        defaults,
    })
}

pub(crate) async fn read_activation_skills(
    txn: &Transaction<'_>,
) -> Result<Vec<SkillRow>, ActivationReadError> {
    txn.query(SKILL_ROWS, &[])
        .await?
        .into_iter()
        .map(SkillRow::decode)
        .collect()
}

fn decode_definition(text: &str) -> Result<Value, ActivationReadError> {
    let value = match serde_json::from_str(text)? {
        Value::String(text) => serde_json::from_str(&text).unwrap_or_default(),
        value => value,
    };
    Ok(match value {
        Value::Object(_) => value,
        _ => Value::Object(Map::new()),
    })
}

fn decode_skill_json(text: Option<&str>, skill: &str) -> Result<Value, ActivationReadError> {
    let Some(text) = text else {
        return Ok(Value::Null);
    };
    match serde_json::from_str(text)? {
        value @ (Value::Object(_) | Value::Array(_)) => Ok(value),
        Value::String(text) => Ok(serde_json::from_str(&text).unwrap_or_default()),
        Value::Null | Value::Bool(false) => Ok(Value::Null),
        Value::Number(number) if number.as_f64() == Some(0.0) => Ok(Value::Null),
        Value::Bool(true) | Value::Number(_) => Err(ActivationReadError::MalformedSkillRow {
            skill: skill.to_owned(),
        }),
    }
}
