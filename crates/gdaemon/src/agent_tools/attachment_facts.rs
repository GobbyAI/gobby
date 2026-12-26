use std::sync::Arc;

use gobby_agents::messaging::admission::{
    DefinitionFacts, DefinitionSource, Resolution, SeatFacts, SendFacts, Target, durable_seats,
};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_core::session_ref::{self, SessionRefError};
use gobby_templates::agent_model::AgentDefinitionBody;
use gobby_templates::{enabled_definition, enabled_definition_in};
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::front_door::admission::agent::LIVE_SESSION_STATUSES;

pub(crate) struct MailboxFacts(pub(crate) Arc<Pool>);

pub(super) struct Sender {
    pub(super) project: Uuid,
    pub(super) machine: Uuid,
    pub(super) spawned: bool,
    pub(super) parent: Option<Uuid>,
}

pub(super) fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}

pub(super) async fn resolve_session(
    client: &Client,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Uuid, DomainError> {
    let project = project.map(|id| id.to_string());
    session_ref::resolve_reference(client, reference, project.as_deref())
        .await
        .map_err(|error| match error {
            SessionRefError::Query(_) => DomainError::internal(error),
            _ => invalid(error.to_string()),
        })?
        .parse()
        .map_err(DomainError::internal)
}

pub(super) async fn sender(client: &Client, id: Uuid) -> Result<Sender, DomainError> {
    let row = client
        .query_opt(
            "SELECT project_id, machine_id, agent_run_id IS NOT NULL OR COALESCE(agent_depth, 0) <> 0,
                    parent_session_id FROM sessions WHERE id = $1",
            &[&id],
        )
        .await
        .map_err(DomainError::internal)?
        .ok_or_else(|| invalid("Sender session not found"))?;
    Ok(Sender {
        project: row.try_get(0).map_err(DomainError::internal)?,
        machine: row.try_get(1).map_err(DomainError::internal)?,
        spawned: row.try_get(2).map_err(DomainError::internal)?,
        parent: row.try_get(3).map_err(DomainError::internal)?,
    })
}

impl SendFacts for MailboxFacts {
    fn resolve<'a>(
        &'a self,
        from: Uuid,
        target: &'a Target,
        project: Option<Uuid>,
    ) -> BoxFut<'a, Result<Resolution, DomainError>> {
        Box::pin(async move {
            let client = self.0.get().await.map_err(DomainError::internal)?;
            let sender = sender(&client, from).await?;
            match target {
                Target::Global | Target::Project => {
                    let kind = if matches!(target, Target::Global) {
                        "global"
                    } else {
                        "project"
                    };
                    broadcast(&client, from, &sender, kind, project).await
                }
                Target::Session(reference) => {
                    let id = resolve_session(&client, reference, Some(sender.project)).await?;
                    drop(client);
                    let recipient = direct_recipient(&self.0, id, project).await?;
                    Ok(direct(
                        "session",
                        Some(id),
                        recipient,
                        json!({"target": "session", "session_id": recipient}),
                    ))
                }
                Target::Parent => {
                    if !sender.spawned {
                        return Err(invalid(
                            "target='parent' is only available to spawned agent sessions",
                        ));
                    }
                    let id = sender
                        .parent
                        .ok_or_else(|| invalid("Sender session has no parent"))?;
                    drop(client);
                    let recipient = direct_recipient(&self.0, id, project).await?;
                    Ok(direct(
                        "parent",
                        None,
                        recipient,
                        json!({"target": "parent", "session_id": recipient}),
                    ))
                }
                Target::Agent(reference) => {
                    let (id, recipient, selector) = agent(&client, reference).await?;
                    drop(client);
                    if project.is_some_and(|project| project != sender.project) {
                        return Err(invalid("Cross-project messaging not allowed."));
                    }
                    let recipient =
                        direct_recipient(&self.0, recipient, Some(sender.project)).await?;
                    Ok(direct("agent", Some(id), recipient, selector))
                }
            }
        })
    }

    fn seats<'a>(
        &'a self,
        sender: Uuid,
        ids: &'a [Uuid],
    ) -> BoxFut<'a, Result<Vec<SeatFacts>, DomainError>> {
        Box::pin(durable_seats(&self.0, self, sender, ids))
    }
}

impl DefinitionSource for MailboxFacts {
    fn enabled<'a>(
        &'a self,
        name: &'a str,
        project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        Box::pin(async move {
            Ok(enabled_definition(&self.0, name, project_id)
                .await
                .map_err(DomainError::internal)?
                .map(|body| definition_facts(&body)))
        })
    }

    fn enabled_in<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        name: &'a str,
        project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        Box::pin(async move {
            Ok(enabled_definition_in(tx, name, project_id)
                .await
                .map_err(DomainError::internal)?
                .map(|body| definition_facts(&body)))
        })
    }
}

fn definition_facts(body: &AgentDefinitionBody) -> DefinitionFacts {
    DefinitionFacts {
        capabilities: strings(&body.normalized()["capabilities"]),
        message_sender_capabilities: strings(&body.normalized()["message_sender_capabilities"]),
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

async fn broadcast(
    client: &Client,
    from: Uuid,
    sender: &Sender,
    kind: &str,
    project: Option<Uuid>,
) -> Result<Resolution, DomainError> {
    let project = if kind == "project" {
        Some(project.unwrap_or(sender.project))
    } else {
        None
    };
    let rows = client
        .query(
            "SELECT id, status FROM sessions WHERE status = ANY($1) AND machine_id = $2
           AND source <> 'system' AND id <> $3 AND ($4::uuid IS NULL OR project_id = $4)
         ORDER BY created_at, id",
            &[
                &&LIVE_SESSION_STATUSES[..],
                &sender.machine,
                &from,
                &project,
            ],
        )
        .await
        .map_err(DomainError::internal)?;
    let mut recipients = Vec::with_capacity(rows.len());
    let mut states = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.try_get(0).map_err(DomainError::internal)?;
        let status: String = row.try_get(1).map_err(DomainError::internal)?;
        recipients.push(id);
        states.push(json!({"session_id": id, "status": status}));
    }
    Ok(Resolution {
        target: kind.into(),
        target_id: None,
        recipients,
        fanout: true,
        selector: Map::from_iter([
            (
                "scope".into(),
                json!({"kind": kind, "machine_id": sender.machine, "project_id": project}),
            ),
            ("recipient_states".into(), Value::Array(states)),
        ]),
    })
}

fn direct(kind: &str, target_id: Option<Uuid>, recipient: Uuid, selector: Value) -> Resolution {
    Resolution {
        target: kind.into(),
        target_id,
        recipients: vec![recipient],
        fanout: false,
        selector: selector.as_object().cloned().unwrap_or_default(),
    }
}

async fn direct_recipient(
    pool: &Pool,
    id: Uuid,
    project: Option<Uuid>,
) -> Result<Uuid, DomainError> {
    let row = pool
        .get()
        .await
        .map_err(DomainError::internal)?
        .query_opt(
            "SELECT s.source, s.project_id, s.status, v.variables ->> '_agent_type'
           FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id WHERE s.id = $1",
            &[&id],
        )
        .await
        .map_err(DomainError::internal)?
        .ok_or_else(|| invalid(format!("Recipient session not found: {id}")))?;
    let source: String = row.try_get(0).map_err(DomainError::internal)?;
    let recipient_project: Uuid = row.try_get(1).map_err(DomainError::internal)?;
    if source == "system" {
        return Err(invalid(
            "The system session delivers daemon and Telegram messages but has no reader, so nothing sent to it is delivered. To answer a Telegram message while this session is attached to that conversation, type the reply normally: it is mirrored there automatically. When not attached, reply with gobby-communications:send_message on the message's channel.",
        ));
    }
    if project.is_some_and(|project| project != recipient_project) {
        return Err(invalid("Recipient session is outside the target project"));
    }
    let status: String = row.try_get(2).map_err(DomainError::internal)?;
    let role: Option<String> = row.try_get(3).map_err(DomainError::internal)?;
    if matches!(status.as_str(), "expired" | "deleted")
        && let Some(role) = role
        && enabled_definition(pool, &role, recipient_project)
            .await
            .map_err(DomainError::internal)?
            .is_some_and(|body| body.declares("follow_relaunch"))
    {
        let holders = pool.get().await.map_err(DomainError::internal)?.query(
            "SELECT s.id FROM sessions s JOIN session_variables v ON v.session_id = s.id
              WHERE s.project_id = $1 AND s.status = ANY($2) AND v.variables ->> '_agent_type' = $3 LIMIT 2",
            &[&recipient_project, &&LIVE_SESSION_STATUSES[..], &role],
        ).await.map_err(DomainError::internal)?;
        if let [holder] = holders.as_slice() {
            return holder.try_get(0).map_err(DomainError::internal);
        }
    }
    Ok(id)
}

async fn agent(client: &Client, reference: &str) -> Result<(Uuid, Uuid, Value), DomainError> {
    let missing = || invalid(format!("Agent target not found or inactive: {reference}"));
    let id: Uuid = reference.parse().map_err(|_| missing())?;
    let row = client
        .query_opt(
            "SELECT ar.status, ar.task_id, child.id, child.status, parent.id, parent.status
           FROM agent_runs ar LEFT JOIN sessions child ON child.id = ar.child_session_id
           LEFT JOIN sessions parent ON parent.id = ar.parent_session_id
          WHERE ar.id = $1 AND ar.status IN ('queued', 'pending', 'running')",
            &[&id],
        )
        .await
        .map_err(DomainError::internal)?
        .ok_or_else(missing)?;
    let status: String = row.try_get(0).map_err(DomainError::internal)?;
    let task: Option<Uuid> = row.try_get(1).map_err(DomainError::internal)?;
    let child: Option<Uuid> = row.try_get(2).map_err(DomainError::internal)?;
    let child_status: Option<String> = row.try_get(3).map_err(DomainError::internal)?;
    let parent: Option<Uuid> = row.try_get(4).map_err(DomainError::internal)?;
    let parent_status: Option<String> = row.try_get(5).map_err(DomainError::internal)?;
    let live =
        |status: Option<&str>| status.is_some_and(|status| LIVE_SESSION_STATUSES.contains(&status));
    let recipient = if live(child_status.as_deref()) {
        child
    } else if live(parent_status.as_deref()) {
        parent
    } else {
        None
    }
    .ok_or_else(|| invalid(format!("Agent target has no deliverable session: {id}")))?;
    Ok((
        id,
        recipient,
        json!({"target": "agent", "agent_run_id": id, "agent_run_status": status, "task_id": task}),
    ))
}
