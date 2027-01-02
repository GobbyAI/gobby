//! Agent preamble adapter for deferred hook startup.

use std::sync::Arc;

use gobby_core::{
    postgres_pool::Pool,
    route_family::BoxFut,
    session_variables::{SessionVariableError, mutate_in},
};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::model::SessionRow;
use gobby_templates::read_named_agent_definition;
use gobby_workflows::{
    engine::{
        observers::{HubObserverReads, ObserverRead},
        receipt_effects::StagedEffects,
    },
    event::{HookEvent, HookResponse},
    templates::{RenderError, TemplateMode, Templates},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::AgentInstructions;
use crate::hook_definition_reads::{NameSource, validate_installed_body};

const INJECTED: &str = "_agent_context_injected";
const REINJECT: &str = "_agent_identity_reinject";
const REHYDRATE: &str = "_agent_context_rehydrate_pending";
const DRIFT: &str = "_agent_definition_drift";
const EFFECTS: &str = "_gobby_staged_effects";
const VARIABLES: &[&str] = &[
    INJECTED,
    REINJECT,
    REHYDRATE,
    DRIFT,
    "is_spawned_agent",
    "_persona_name",
    "_agent_type",
    "seat_context",
    "project_policy",
];

pub struct HubAgentInstructions {
    pool: Arc<Pool>,
    reads: HubObserverReads,
    templates: Templates,
}

impl HubAgentInstructions {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            reads: HubObserverReads::new(Arc::clone(&pool)),
            pool,
            templates: Templates::new(),
        }
    }
}

impl AgentInstructions for HubAgentInstructions {
    fn inject<'a>(
        &'a self,
        _event: &'a HookEvent,
        session: &'a SessionRow,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let mut variables = match self.reads.variable_subset(session.id, VARIABLES).await {
                ObserverRead::Available(variables) => variables,
                ObserverRead::Missing => Map::new(),
                ObserverRead::Unavailable | ObserverRead::Deadline => {
                    return Err(unavailable(
                        "Agent instructions could not read session variables",
                    ));
                }
            };
            if !reinjection_pending(&variables) {
                if truthy(variables.get(INJECTED)) {
                    return Ok(());
                }
                if session.message_count.unwrap_or_default() > 0
                    || session.turn_count.unwrap_or_default() > 0
                {
                    self.mark_prior_activity(session).await?;
                    return Ok(());
                }
            }

            let spawned = truthy(variables.get("is_spawned_agent"));
            let persona = (!spawned)
                .then(|| variables.get("_persona_name"))
                .flatten()
                .filter(|name| truthy(Some(name)));
            let name = match persona.or_else(|| variables.get("_agent_type")) {
                Some(Value::String(name)) => name.as_str(),
                None => "default",
                Some(_) => return Ok(()),
            };
            let Some(prompt) = self.prompt(session, name, spawned).await? else {
                return Ok(());
            };
            for key in ["seat_context", "project_policy"] {
                if variables.get(key).is_none_or(Value::is_null) {
                    variables.insert(key.to_owned(), json!({}));
                }
            }
            let mut preamble = self
                .templates
                .render(TemplateMode::Rule, &prompt, &variables)
                .map_err(|error| match error {
                    // A prompt the sandbox refuses must not refuse the hook: Python allows it.
                    RenderError::Security(_) => HandlerError::Handler {
                        message: "Agent instructions hold a refused template".to_owned(),
                    },
                    _ => unavailable("Agent instructions could not render the installed prompt"),
                })?;

            let mut updates = Map::from_iter([
                (INJECTED.to_owned(), Value::Bool(true)),
                (REINJECT.to_owned(), Value::Bool(false)),
                (REHYDRATE.to_owned(), Value::Bool(false)),
            ]);
            if let Some(drift) = variables
                .get(DRIFT)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                preamble.push_str("\n\n");
                preamble.push_str(drift);
                updates.insert(DRIFT.to_owned(), Value::Null);
            }
            let previous = response
                .metadata
                .get(EFFECTS)
                .filter(|value| value.is_object())
                .map(StagedEffects::deserialize)
                .transpose()
                .map_err(|_| {
                    unavailable("Agent instructions could not read existing receipt effects")
                })?
                .unwrap_or_default();
            let staged = previous.merge(&StagedEffects {
                session_id: Some(json!(session.id)),
                session_variables: Some(Value::Object(updates)),
                ..StagedEffects::default()
            });
            let staged = serde_json::to_value(staged)
                .map_err(|_| unavailable("Agent instructions could not stage receipt effects"))?;
            response.add_context([("agent_prompt".to_owned(), preamble)], true);
            response.metadata.insert(EFFECTS.to_owned(), staged);
            Ok(())
        })
    }
}

impl HubAgentInstructions {
    async fn mark_prior_activity(&self, session: &SessionRow) -> Result<(), HandlerError> {
        self.pool
            .transaction(None, async |transaction| {
                mutate_in(
                    transaction,
                    session.id,
                    &[INJECTED, REINJECT, REHYDRATE],
                    false,
                    |variables| {
                        if reinjection_pending(variables) || truthy(variables.get(INJECTED)) {
                            return ((), false);
                        }
                        variables.insert(INJECTED.to_owned(), Value::Bool(true));
                        ((), true)
                    },
                )
                .await
            })
            .await
            .map_err(|_: SessionVariableError| {
                unavailable("Agent instructions could not mark the existing session")
            })
    }

    async fn prompt(
        &self,
        session: &SessionRow,
        name: &str,
        spawned: bool,
    ) -> Result<Option<String>, HandlerError> {
        let project_id = session.project_id.to_string();
        let row = read_named_agent_definition(&self.pool, name, Some(&project_id))
            .await
            .map_err(|_| {
                unavailable("Agent instructions could not resolve the installed definition")
            })?;
        let (surface, prompt) = if spawned {
            ("spawn", "agent")
        } else {
            ("persona", "persona")
        };
        let definition = match row {
            Some(row) => {
                let body = row.body;
                // The installed definition resolver refuses this removed authority field.
                if body.contains_key("terminal_backend") {
                    return Err(HandlerError::Handler {
                        message: "Agent instructions refused a definition with terminal_backend"
                            .to_owned(),
                    });
                }
                validate_installed_body(body, &row.identity.name, NameSource::Body).ok()
            }
            None => None,
        };
        let Some(definition) = definition else {
            // Python's built-in default fallback supports the spawn surface only.
            return Ok((name == "default" && spawned)
                .then(|| "Work from the supplied task prompt.".to_owned()));
        };
        let body = definition.normalized();
        let supported = body["surfaces"]
            .as_array()
            .is_some_and(|surfaces| surfaces.iter().any(|value| value.as_str() == Some(surface)));
        Ok(supported
            .then(|| body["prompts"][prompt].as_str())
            .flatten()
            .map(str::to_owned))
    }
}

pub(super) fn take_staged_effects(
    response: &mut HookResponse,
) -> Result<Option<StagedEffects>, HandlerError> {
    response
        .metadata
        .remove(EFFECTS)
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| unavailable("Agent instructions could not carry receipt effects"))
}

fn reinjection_pending(variables: &Map<String, Value>) -> bool {
    truthy(variables.get(REINJECT)) || truthy(variables.get(REHYDRATE))
}

pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(items)) => !items.is_empty(),
    }
}

fn unavailable(message: &str) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: message.to_owned(),
    }
}
