use std::{borrow::Cow, sync::Arc};

use chrono::{DateTime, TimeZone};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_ref::py_isdigit;
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use gobby_sessions::lineage;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_sessions::variables::full_layered_variables;
use gobby_tasks::detail::load_task;
use gobby_tasks::query::{ListFilters, list_tasks_snapshot};
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference};
use gobby_tasks::session_refs::found_work_task_links;
use gobby_tasks::write::WriteError;
use gobby_tasks::write::claims::{ObserverLinkAction, claim_lineage_task, link_session_task};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use super::reads::{ClaimRepair, ObserverRead, SessionRow, TaskLink, TaskRow, VariableMutator};

/// Hub operations for the native lifecycle observers.
pub struct HubObserverReads {
    pool: Arc<Pool>,
}

impl HubObserverReads {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    pub async fn claim_task(
        &self,
        task_id: &str,
        session_id: Uuid,
        expected_owner: Uuid,
    ) -> ObserverRead<ClaimRepair> {
        let Ok(task_id) = Uuid::parse_str(task_id) else {
            return ObserverRead::Unavailable;
        };
        match claim_lineage_task(&self.pool, task_id, session_id, expected_owner).await {
            Ok(true) => ObserverRead::Available(ClaimRepair::Applied),
            Ok(false) => ObserverRead::Available(ClaimRepair::Stale),
            Err(error) => write_failure(error),
        }
    }

    pub async fn link_task(
        &self,
        session_id: Uuid,
        task_id: &str,
        action: &str,
    ) -> ObserverRead<()> {
        let Ok(task_id) = Uuid::parse_str(task_id) else {
            return ObserverRead::Unavailable;
        };
        let action = match action {
            "claimed" => ObserverLinkAction::Claimed,
            "worked_on" => ObserverLinkAction::WorkedOn,
            _ => return ObserverRead::Unavailable,
        };
        match link_session_task(&self.pool, session_id, task_id, action).await {
            Ok(()) => ObserverRead::Available(()),
            Err(error) => write_failure(error),
        }
    }

    pub async fn variable_subset(
        &self,
        session_id: Uuid,
        keys: &[&str],
    ) -> ObserverRead<Map<String, Value>> {
        let result = self
            .pool
            .read_snapshot(async |tx| full_layered_variables(tx, session_id).await)
            .await;
        match result {
            Ok(mut variables) => {
                variables.retain(|name, _| keys.contains(&name.as_str()));
                ObserverRead::Available(variables)
            }
            Err(SessionVariableError::Transaction(error)) => read_failure(error),
            Err(_) => ObserverRead::Unavailable,
        }
    }

    pub async fn mutate_variables(
        &self,
        session_id: Uuid,
        keys: &[&str],
        mutator: VariableMutator<'_>,
    ) -> ObserverRead<()> {
        match self
            .pool
            .transaction(None, async move |tx| {
                mutate_in(tx, session_id, keys, false, |variables| {
                    ((), mutator(variables))
                })
                .await
            })
            .await
        {
            Ok(()) => ObserverRead::Available(()),
            Err(SessionVariableError::Transaction(error)) => read_failure(error),
            Err(_) => ObserverRead::Unavailable,
        }
    }

    pub async fn is_ancestor(&self, ancestor: Uuid, descendant: Uuid) -> ObserverRead<bool> {
        match self
            .pool
            .transaction(None, async |tx| {
                lineage::is_ancestor(tx, ancestor, descendant).await
            })
            .await
        {
            Ok(is_ancestor) => ObserverRead::Available(is_ancestor),
            Err(error) => read_failure(error),
        }
    }

    pub async fn task(&self, task_id: &str) -> ObserverRead<TaskRow> {
        self.task_by_ref(None, task_id).await
    }

    pub async fn task_by_ref(
        &self,
        project_id: Option<&str>,
        task_ref: &str,
    ) -> ObserverRead<TaskRow> {
        let Ok(project_id) = project_id.map(Uuid::parse_str).transpose() else {
            return ObserverRead::Missing;
        };
        let project = project_id.map(|id| id.to_string());
        let is_sequence = task_ref.contains('#') || py_isdigit(task_ref);
        if (is_sequence && project.is_none())
            || (!is_sequence && Uuid::parse_str(task_ref).is_err())
        {
            return ObserverRead::Missing;
        }

        let row = async {
            let client = self.pool.get().await?;
            let id = match project.as_deref().filter(|_| is_sequence) {
                Some(project) => match resolve_task_reference(&client, task_ref, project).await? {
                    ScopedRefResolution::Found(id) => Cow::Owned(id),
                    _ => return Ok::<_, TransactionError>(None),
                },
                None => Cow::Borrowed(task_ref),
            };
            let row = load_task(&client, &id).await?;
            // Recheck the project on the loaded row after reference resolution.
            Ok(row.filter(|fields| {
                project.as_deref().is_none_or(|project| {
                    fields.get("project_id").and_then(Value::as_str) == Some(project)
                })
            }))
        }
        .await;
        match row {
            Ok(Some(fields)) => {
                task_projection(fields).map_or(ObserverRead::Unavailable, ObserverRead::Available)
            }
            Ok(None) => ObserverRead::Missing,
            Err(error) => read_failure(error),
        }
    }

    pub async fn claimed_tasks_of(&self, session_id: Uuid) -> ObserverRead<Vec<TaskRow>> {
        let page = async {
            let mut client = self.pool.get().await?;
            let owner = session_id.to_string();
            let filters = ListFilters {
                owner: Some(&owner),
                ..ListFilters::default()
            };
            // The observer reads the same first page as the Python storage call.
            list_tasks_snapshot(&mut client, &filters, 50, 0)
                .await
                .map_err(TransactionError::from)
        }
        .await;
        match page {
            Ok(page) => page
                .rows
                .into_iter()
                .map(|(full, _)| match full {
                    Value::Object(fields) => task_projection(fields),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
                .map_or(ObserverRead::Unavailable, ObserverRead::Available),
            Err(error) => read_failure(error),
        }
    }

    pub async fn session_task_links(&self, session_id: Uuid) -> ObserverRead<Vec<TaskLink>> {
        let links = async {
            let client = self.pool.get().await?;
            found_work_task_links(&**client, session_id)
                .await
                .map_err(TransactionError::from)
        }
        .await;
        match links {
            Ok(links) => links
                .into_iter()
                .map(|link| {
                    Some(TaskLink {
                        action: link.action,
                        link_created_at: Some(offset_time(link.link_created_at)?),
                    })
                })
                .collect::<Option<Vec<_>>>()
                .map_or(ObserverRead::Unavailable, ObserverRead::Available),
            Err(error) => read_failure(error),
        }
    }

    /// Read the observer fields for the caller's verified session ID.
    pub async fn session(&self, session_id: Uuid) -> ObserverRead<SessionRow> {
        match self.session_row(session_id).await {
            ObserverRead::Available(row) => ObserverRead::Available(SessionRow {
                session_type: row.session_type,
                chat_mode: row.chat_mode,
                transcript_path: row.transcript_path,
                context_used_tokens: row.context_used_tokens.map(i64::from),
                context_window: row.context_window.map(i64::from),
                parent_session_id: row.parent_session_id.map(|parent| parent.to_string()),
                terminal_context: row.terminal_context,
            }),
            ObserverRead::Missing => ObserverRead::Missing,
            ObserverRead::Unavailable => ObserverRead::Unavailable,
            ObserverRead::Deadline => ObserverRead::Deadline,
        }
    }

    /// Read the owner row for a verified observer session before any host access.
    pub async fn session_row(
        &self,
        session_id: Uuid,
    ) -> ObserverRead<gobby_sessions::model::SessionRow> {
        match self
            .pool
            .transaction(None, async |tx| {
                let rows = session_rows(
                    tx,
                    SessionSelector::SessionIds(&[session_id]),
                    RowLock::None,
                )
                .await?;
                Ok::<_, TransactionError>(rows.into_iter().next())
            })
            .await
        {
            Ok(Some(row)) => ObserverRead::Available(row),
            Ok(None) => ObserverRead::Missing,
            Err(error) => read_failure(error),
        }
    }
}

fn read_failure<T>(error: TransactionError) -> ObserverRead<T> {
    match error {
        TransactionError::Server(error)
            if error.code().is_some_and(|code| code.code() == "57014") =>
        {
            ObserverRead::Deadline
        }
        _ => ObserverRead::Unavailable,
    }
}

fn write_failure<T>(error: WriteError) -> ObserverRead<T> {
    match error {
        WriteError::Transaction(error) => read_failure(error),
        _ => ObserverRead::Unavailable,
    }
}

fn task_projection(mut fields: Map<String, Value>) -> Option<TaskRow> {
    let labels = fields.remove("labels").filter(|value| !value.is_null());
    let additional_skills = fields
        .remove("additional_skills")
        .filter(|value| !value.is_null());
    let text = |key| fields.get(key).and_then(Value::as_str).map(str::to_owned);
    Some(TaskRow {
        id: text("id")?,
        seq_num: fields.get("seq_num").and_then(Value::as_i64),
        claimed_by_session_id: text("claimed_by_session_id"),
        closed_at: projected_time(fields.get("closed_at"))?,
        is_escalated: fields.get("is_escalated").and_then(Value::as_bool)?,
        escalated_at: projected_time(fields.get("escalated_at"))?,
        labels,
        additional_skills,
        validation_criteria: text("validation_criteria"),
        category: text("category"),
    })
}

fn projected_time(value: Option<&Value>) -> Option<Option<OffsetDateTime>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(value) => {
            let parsed = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
            Some(Some(offset_time(parsed)?))
        }
    }
}

fn offset_time(time: DateTime<impl TimeZone>) -> Option<OffsetDateTime> {
    let nanos =
        i128::from(time.timestamp()) * 1_000_000_000 + i128::from(time.timestamp_subsec_nanos());
    OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()
}
