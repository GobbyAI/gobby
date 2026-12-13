//! Binds the 5a session and spawn helper cases to the production exports. Each read goes to the
//! case's scripted seam as `(kind, arguments)`; every answer comes from the production helpers.

use std::future::ready;
use std::path::PathBuf;

use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::helpers::paths::{self, PathHost};
use gobby_workflows::condition::helpers::seats;
use gobby_workflows::condition::helpers::sessions::{NamedDefinition, Reads};
use gobby_workflows::condition::helpers::spawn::{self, SpawnError};
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, MessageRecord, QueryFuture, SessionQueries,
    SessionRecord, SessionRole,
};
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};

use super::{Failure, Outcome, Seam};

#[path = "checkout_native.rs"]
mod checkout;
use checkout::{LexicalNode, NODE_CWD};

/// The production answer for one case.
pub fn run(helper: &str, input: Value, seam: Seam<'_>) -> Outcome {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime");
    let mut queries = Scripted { seam };
    let mut reads = Reads::new(&mut queries);
    runtime.block_on(answer(helper, &input, &mut reads))
}

async fn answer(helper: &str, input: &Value, reads: &mut Reads<'_, Scripted<'_>>) -> Outcome {
    let arg = |name: &str| Native::from_json(&input[name]).expect("JSON argument");
    let caller = arg("caller");
    let flag = |result: Result<bool, SpawnError>| result.map(Value::Bool).map_err(spawn_failure);
    match helper {
        "send_message_target_allowed" => flag(
            spawn::send_message_target_allowed(reads, &caller, &arg("agent_type"), &arg("target"))
                .await,
        ),
        "session_refs_equal" => {
            seats::session_refs_equal(reads, &caller, &arg("left"), &arg("right"))
                .await
                .map(Value::Bool)
                .map_err(helper_failure)
        }
        "session_composer_state" => seats::session_composer_state(reads, &caller, &arg("target"))
            .await
            .map(Value::String)
            .map_err(helper_failure),
        "operator_session" => flag(spawn::operator_session(reads, &caller).await),
        "spawn_target_allowed" => flag(
            spawn::spawn_target_allowed(
                reads,
                &caller,
                &arg("tool_name"),
                &arg("agent"),
                input["target_project_id"].as_str(),
            )
            .await,
        ),
        "spawner_admitted" => flag(
            spawn::spawner_admitted(
                reads,
                &caller,
                &arg("agent"),
                &arg("project_path"),
                &arg("parent_session_id"),
            )
            .await,
        ),
        "spawn_capabilities_allowed" => flag(
            spawn::spawn_capabilities_allowed(
                reads,
                &caller,
                &arg("agent"),
                &arg("project_path"),
                &arg("parent_session_id"),
                &arg("authority_capability"),
            )
            .await,
        ),
        "network_override_allowed" => flag(spawn::network_override_allowed(reads, &caller).await),
        "seat_readiness_completed" => {
            seats::seat_readiness_completed(reads, &caller, &arg("tool_output"))
                .await
                .map(Value::Bool)
                .map_err(helper_failure)
        }
        "agent_workspace_read_violation" => {
            let host = PathHost {
                workspaces_root: input["root"].as_str().map(PathBuf::from),
                ..PathHost::default()
            };
            let mut identities = checkout::identities(input);
            let local = LocalCheckout::default();
            let mut node = LexicalNode { first: None };
            let mut delivery =
                CheckoutReads::new(checkout::machine(input), NODE_CWD, &local, &mut node);
            let bound = [
                arg("event_data"),
                arg("tool_input"),
                arg("variables"),
                caller.clone(),
            ];
            paths::agent_workspace_read_violation(
                reads,
                &mut delivery,
                &host,
                &mut identities,
                &bound,
            )
            .await
            .map(Value::Bool)
            .map_err(helper_failure)
        }
        // Bound with the path machinery of 5c.
        _ => Err(Failure::Unavailable),
    }
}

fn spawn_failure(error: SpawnError) -> Failure {
    match error {
        SpawnError::Invalid => Failure::Invalid,
        SpawnError::FallbackDepth => Failure::FallbackDepth,
        SpawnError::Read(error) => helper_failure(error),
    }
}

fn helper_failure(error: HelperError) -> Failure {
    match error {
        HelperError::Exception => Failure::Invalid,
        _ => Failure::ReadError,
    }
}

pub(super) struct Scripted<'s> {
    pub(super) seam: Seam<'s>,
}

impl Scripted<'_> {
    fn ask<T: Send + 'static>(
        &mut self,
        kind: &str,
        args: Value,
        read: impl FnOnce(Value) -> T,
    ) -> QueryFuture<'static, T> {
        let answer = (self.seam)(kind, args)
            .map(read)
            .map_err(|_| HelperError::Seam);
        Box::pin(ready(answer))
    }
}

fn text(record: &Value, name: &str) -> Option<String> {
    record[name].as_str().map(str::to_owned)
}

fn strings(record: &Value, name: &str) -> Option<Vec<String>> {
    record[name].as_array().map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

/// A scripted body with `AgentDefinitionBody`'s defaults.
fn definition(record: &Value) -> DefinitionRecord {
    DefinitionRecord {
        name: text(record, "name").unwrap_or_default(),
        enabled: record["enabled"].as_bool().unwrap_or(false),
        terminal_backend: false,
        capabilities: strings(record, "capabilities").unwrap_or_default(),
        direct_integration_commit_paths: strings(record, "direct_integration_commit_paths")
            .unwrap_or_default(),
        spawnable_agents: strings(record, "spawnable_agents").unwrap_or_default(),
        spawner_capabilities: strings(record, "spawner_capabilities").unwrap_or_default(),
        fallback_agent: text(record, "fallback_agent"),
        send_message_targets: strings(record, "send_message_targets")
            .unwrap_or_else(|| vec!["parent".to_owned()]),
        rule_selection: Default::default(),
    }
}

impl SessionQueries for Scripted<'_> {
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        let args = json!({"ref": reference, "project_id": project_id});
        self.ask("session", args, |record| {
            (!record.is_null()).then(|| SessionRecord {
                id: text(&record, "id").unwrap_or_default(),
                project_id: text(&record, "project_id"),
                parent_id: text(&record, "parent_id"),
                source: text(&record, "source"),
                agent_run_id: text(&record, "agent_run_id"),
                agent_depth: record["agent_depth"].as_i64().unwrap_or(0),
            })
        })
    }

    fn has_pending_messages<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        self.ask(
            "has_pending_messages",
            json!({"session_id": session_id}),
            |reply| reply.as_bool().unwrap_or(false),
        )
    }

    fn has_pending_stop_signal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        self.ask(
            "has_pending_stop_signal",
            json!({"session_id": session_id}),
            |reply| reply.as_bool().expect("scripted boolean"),
        )
    }

    fn pending_message_count<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, u64> {
        self.ask(
            "pending_message_count",
            json!({"session_id": session_id}),
            |reply| reply.as_u64().unwrap_or(0),
        )
    }

    fn role<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, SessionRole> {
        self.ask("role", json!({"session_id": session_id}), |reply| {
            if reply == json!({"unavailable": true}) {
                return SessionRole::Unavailable;
            }
            SessionRole::Admitted((!reply.is_null()).then_some(reply))
        })
    }

    fn live_terminal<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, Option<String>> {
        self.ask(
            "live_terminal",
            json!({"session_id": session_id}),
            |reply| reply.as_str().map(str::to_owned),
        )
    }

    fn composer<'a>(&'a mut self, terminal_id: &'a str) -> QueryFuture<'a, String> {
        self.ask("composer", json!({"terminal_id": terminal_id}), |reply| {
            reply.as_str().unwrap_or_default().to_owned()
        })
    }

    fn agent_run<'a>(&'a mut self, run_id: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        self.ask("agent_run", json!({"run_id": run_id}), |record| {
            (!record.is_null()).then(|| AgentRunRecord {
                agent_name: text(&record, "agent_name"),
                child_session_id: text(&record, "child_session_id"),
            })
        })
    }

    fn message<'a>(&'a mut self, message_id: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        self.ask("message", json!({"message_id": message_id}), |record| {
            (!record.is_null()).then(|| MessageRecord {
                from_session: text(&record, "from_session").unwrap_or_default(),
                to_session: text(&record, "to_session").unwrap_or_default(),
                content: text(&record, "content").unwrap_or_default(),
            })
        })
    }

    fn project_context<'a>(
        &'a mut self,
        path: &'a str,
    ) -> QueryFuture<'a, Option<Map<String, Value>>> {
        self.ask(
            "project_context",
            json!({"path": path}),
            |reply| match reply {
                Value::Object(context) => Some(context),
                _ => None,
            },
        )
    }

    fn assigned_run_checkout<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<String>> {
        self.ask(
            "assigned_checkout",
            json!({"session_id": session_id}),
            |reply| reply.as_str().map(str::to_owned),
        )
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        session_id: &'a str,
        folder: &'a str,
    ) -> QueryFuture<'a, bool> {
        self.ask(
            "predecessor_folder",
            json!({"session_id": session_id, "folder": folder}),
            |reply| reply.as_bool().expect("scripted predecessor permission"),
        )
    }
}

impl AgentDefinitions for Scripted<'_> {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        self.ask(
            "session_definition",
            json!({"session_id": session_id}),
            |record| (!record.is_null()).then(|| definition(&record)),
        )
    }

    fn named_definition<'a>(
        &'a mut self,
        name: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, NamedDefinition> {
        let args = json!({"name": name, "project_id": project_id});
        self.ask("named_definition", args, |record| {
            (!record.is_null()).then(|| Ok(definition(&record)))
        })
    }
}
