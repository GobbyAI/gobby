//! Binds the helper cases to the production exports. Scripted seam replies stand in for the
//! owners' reads; every answer comes from the production helpers.

use std::future::ready;

use gobby_workflows::condition::helpers::sessions::{
    LaunchError, Reads, session_declares_capability, spawn_authority_session,
};
use gobby_workflows::condition::helpers::{self, INVENTORY};
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, DefinitionRecord, QueryFuture, SessionQueries, SessionRecord,
};
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::condition::{Args, HelperError};
use serde_json::{Value, json};

use super::{Failure, HelperCase, Invocation, Outcome, Seam};

/// The production answer for a bound case, or `None` for a case no green has bound yet.
pub fn bound(case: HelperCase, input: &Value, seam: Seam<'_>) -> Option<Outcome> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime");
    let bound = matches!(
        case,
        HelperCase::Inventory
            | HelperCase::SessionScope
            | HelperCase::Capabilities
            | HelperCase::DeclaredPaths
            | HelperCase::LaunchAuthority
            | HelperCase::DeliveryTool
            | HelperCase::PendingMessages
    );
    if !bound {
        return None;
    }
    let mut queries = Scripted { seam };
    let mut reads = Reads::new(&mut queries);
    Some(runtime.block_on(answer(case, input, &mut reads)))
}

async fn answer(case: HelperCase, input: &Value, reads: &mut Reads<'_, Scripted<'_>>) -> Outcome {
    match case {
            HelperCase::Inventory => Ok(json!(INVENTORY)),
            HelperCase::SessionScope => {
                call(&mut *reads, "send_keys_target_in_scope", [
                    &input["caller"],
                    &input["target"],
                ])
                .await
            }
            HelperCase::Capabilities => {
                let session = text(&input["session"]);
                let capability = text(&input["capability"]);
                let holds = call(&mut *reads, "session_has_capability", [
                    &input["session"],
                    &input["capability"],
                ])
                .await?;
                let declares = session_declares_capability(&mut *reads, &session, &capability)
                    .await
                    .map_err(failure)?;
                Ok(json!({"holds": holds, "declares": declares}))
            }
            HelperCase::DeclaredPaths => {
                call(&mut *reads, "session_declared_paths_cover", [
                    &input["session"],
                    &input["paths"],
                ])
                .await
            }
            HelperCase::LaunchAuthority => {
                spawn_authority_session(&mut *reads, input["caller"].as_str())
                    .await
                    .map(Value::String)
                    .map_err(|error| match error {
                        LaunchError::Depth => Failure::LaunchDepth,
                        LaunchError::Read(error) => failure(error),
                        _ => Failure::Unavailable,
                    })
            }
            HelperCase::DeliveryTool => call(&mut *reads, "is_message_delivery_tool", [input]).await,
            HelperCase::PendingMessages => {
                let session = &input["session"];
                let query = input["query"].as_str().unwrap_or_default();
                let has = matches!(query, "has" | "both");
                let count = matches!(query, "count" | "both");
                let has = if has {
                    Some(call(&mut *reads, "has_pending_messages", [session]).await?)
                } else {
                    None
                };
                let count = if count {
                    Some(call(&mut *reads, "pending_message_count", [session]).await?)
                } else {
                    None
                };
                Ok(match (has, count) {
                    (Some(has), Some(count)) => json!([has, count]),
                    (Some(only), None) | (None, Some(only)) => only,
                    (None, None) => Value::Null,
                })
            }
            _ => Err(Failure::Unavailable),
    }
}

async fn call<const N: usize>(
    reads: &mut Reads<'_, Scripted<'_>>,
    name: &str,
    args: [&Value; N],
) -> Outcome {
    let args = Args {
        positional: args.iter().map(|arg| native(arg)).collect(),
        keywords: Vec::new(),
    };
    match helpers::call_session_helper(reads, name, &args).await {
        Some(Ok(value)) => Ok(value.to_json()),
        Some(Err(error)) => Err(failure(error)),
        None => Err(Failure::Unavailable),
    }
}

fn native(value: &Value) -> Native {
    Native::from_json(value).expect("fixture JSON is shallow")
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn failure(error: HelperError) -> Failure {
    match error {
        HelperError::UnavailableReader => Failure::UnavailableReader,
        _ => Failure::Unavailable,
    }
}

fn helper_error(failure: Failure) -> HelperError {
    match failure {
        Failure::UnavailableReader => HelperError::UnavailableReader,
        _ => HelperError::Seam,
    }
}

struct Scripted<'s> {
    seam: Seam<'s>,
}

impl Scripted<'_> {
    fn ask<T: Send + 'static>(
        &mut self,
        call: Invocation,
        read: impl FnOnce(Value) -> T,
    ) -> QueryFuture<'static, T> {
        let answer = (self.seam)(call).map(read).map_err(helper_error);
        Box::pin(ready(answer))
    }
}

fn field(record: &Value, name: &str) -> Option<String> {
    record[name].as_str().map(str::to_owned)
}

impl SessionQueries for Scripted<'_> {
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        _project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        let reference = reference.to_owned();
        self.ask(Invocation::Session(json!(reference)), move |record| {
            (!record.is_null()).then(|| SessionRecord {
                id: field(&record, "id").unwrap_or(reference),
                project_id: field(&record, "project_id"),
                parent_id: field(&record, "parent_id"),
                source: field(&record, "source"),
                agent_run_id: field(&record, "agent_run_id"),
            })
        })
    }

    fn has_pending_messages<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        self.ask(Invocation::HasPendingMessages(json!(session_id)), |answer| {
            answer.as_bool().expect("scripted boolean")
        })
    }

    fn pending_message_count<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, u64> {
        self.ask(Invocation::PendingMessageCount(json!(session_id)), |answer| {
            answer.as_u64().expect("scripted count")
        })
    }
}

impl AgentDefinitions for Scripted<'_> {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        self.ask(Invocation::Definition(json!(session_id)), |record| {
            let strings = |name: &str| -> Vec<String> {
                record[name]
                    .as_array()
                    .map(|items| items.iter().filter_map(|item| item.as_str()).map(str::to_owned).collect())
                    .unwrap_or_default()
            };
            (!record.is_null()).then(|| DefinitionRecord {
                enabled: record["enabled"].as_bool().unwrap_or(false),
                capabilities: strings("capabilities"),
                direct_integration_commit_paths: strings("direct_integration_commit_paths"),
            })
        })
    }
}
