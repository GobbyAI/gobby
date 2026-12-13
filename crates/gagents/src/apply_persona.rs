//! Session persona activation.

use std::{error::Error, fmt};

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::{SessionVariableError, merge_variables_in};
use gobby_sessions::variables::stored_or_default;
use gobby_templates::{Definition, DefinitionReadError, resolve_definition};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::activation_reads::{ActivationReadError, SkillRow, read_activation_skills};
use crate::apply_definition::{ActivationTask, is_reserved_activation_variable};
use crate::definitions::colliding_variable_error;
use crate::personas::persona_definition_changes;

pub struct ApplyPersonaInput<'a> {
    pub session_id: Uuid,
    pub agent: &'a str,
    pub variables: Option<&'a Map<String, Value>>,
    pub task: ActivationTask<'a>,
}

pub struct ApplyPersonaAnswer {
    pub answer: Value,
    pub invalid_definition: Option<String>,
}

pub enum ApplyPersonaError {
    Transaction(TransactionError),
    Variables(SessionVariableError),
    Definition(DefinitionReadError),
    Rows(ActivationReadError),
}

impl fmt::Display for ApplyPersonaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transaction(error) => error.fmt(formatter),
            Self::Variables(error) => error.fmt(formatter),
            Self::Definition(error) => error.fmt(formatter),
            Self::Rows(ActivationReadError::MalformedSkillRow { .. }) => {
                formatter.write_str("A skill has malformed metadata")
            }
            Self::Rows(error) => error.fmt(formatter),
        }
    }
}

impl fmt::Debug for ApplyPersonaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ApplyPersonaError")
            .field(&self.to_string())
            .finish()
    }
}

impl Error for ApplyPersonaError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Transaction(error) => Some(error),
            Self::Variables(error) => Some(error),
            Self::Definition(error) => Some(error),
            Self::Rows(ActivationReadError::MalformedSkillRow { .. }) => None,
            Self::Rows(error) => Some(error),
        }
    }
}

impl From<TransactionError> for ApplyPersonaError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

pub async fn apply_persona(
    pool: &Pool,
    input: ApplyPersonaInput<'_>,
) -> Result<ApplyPersonaAnswer, ApplyPersonaError> {
    pool.transaction(None, async |tx| {
        let clearing = input.agent == "default";
        let stored_agent = if clearing {
            stored_or_default(tx, input.session_id, "_agent_type")
                .await
                .map_err(ApplyPersonaError::Variables)?
        } else {
            None
        };
        let agent = stored_agent
            .as_ref()
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(input.agent);
        let project_id = tx
            .query_opt(
                "SELECT project_id FROM sessions WHERE id = $1",
                &[&input.session_id],
            )
            .await?
            .map(|row| row.get("project_id"));
        let definition = match resolve_definition(tx, agent, project_id).await {
            Ok(Definition::Found(definition)) => definition,
            Ok(other) => {
                let mut answer = refusal(&format!("Agent definition '{agent}' not found"));
                if matches!(other, Definition::Invalid) {
                    answer.invalid_definition = Some(agent.to_owned());
                }
                return Ok(answer);
            }
            Err(DefinitionReadError::RetiredTerminalBackend) => {
                return Ok(refusal(&format!("Agent definition '{agent}' is not valid")));
            }
            Err(error) => return Err(ApplyPersonaError::Definition(error)),
        };
        let body = definition.body.normalized();
        let name = body["name"].as_str().unwrap_or(agent);
        if !clearing
            && !body["surfaces"]
                .as_array()
                .is_some_and(|surfaces| surfaces.iter().any(|surface| surface == "persona"))
        {
            return Ok(refusal(&format!(
                "Agent definition '{name}' does not support the 'persona' surface"
            )));
        }
        let task_variables = match input.task {
            ActivationTask::Refused => {
                return Ok(refusal("The persona task could not be resolved"));
            }
            ActivationTask::Resolved { reference } => {
                Map::from_iter([("assigned_task_id".into(), json!(reference))])
            }
            ActivationTask::None => Map::new(),
        };
        let skills = match read_activation_skills(tx).await {
            Ok(skills) => skills,
            Err(ActivationReadError::MalformedSkillRow { .. }) => {
                return Ok(refusal("A skill has malformed metadata"));
            }
            Err(error) => return Err(ApplyPersonaError::Rows(error)),
        };
        let skill_facts: Vec<_> = skills.iter().map(SkillRow::facts).collect();
        let Ok((mut changes, active_skills)) = persona_definition_changes(body, &skill_facts)
        else {
            return Ok(refusal("A skill has malformed metadata"));
        };
        if clearing {
            changes.insert("_persona_name".into(), Value::Null);
        }
        if let Some(error) = colliding_variable_error(
            input.variables,
            &changes,
            &task_variables,
            is_reserved_activation_variable,
        ) {
            return Ok(refusal(&error));
        }
        changes.extend(task_variables);
        if let Some(caller_variables) = input.variables {
            changes.extend(caller_variables.clone());
        }
        merge_variables_in(tx, input.session_id, &changes)
            .await
            .map_err(ApplyPersonaError::Variables)?;
        let active_skills = match active_skills {
            Some(names) => json!(names.len()),
            None => json!("all"),
        };
        Ok(ApplyPersonaAnswer {
            answer: json!({
                "success": true,
                "mode": "persona",
                "persona_applied": name,
                "active_skills": active_skills,
                "message": format!("Persona '{name}' will be injected on the next user turn."),
            }),
            invalid_definition: None,
        })
    })
    .await
}

fn refusal(error: &str) -> ApplyPersonaAnswer {
    ApplyPersonaAnswer {
        answer: json!({"success": false, "error": error}),
        invalid_definition: None,
    }
}
