use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{FromRow, RowError, TransactionError};
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use tokio_postgres::Row;
use uuid::Uuid;

use super::{AttentionSnapshot, AttentionStore, load_snapshot_states};

/// Visibility resolved by the trusted caller before loading a roster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RosterScope {
    AllProjects,
    Project(Uuid),
}

#[derive(Debug)]
pub struct AttentionRoster {
    pub snapshot: AttentionSnapshot,
    pub entries: Vec<RosterEntry>,
    pub(crate) blocked_reasons_by_session: Option<BTreeMap<String, BTreeSet<String>>>,
}

#[derive(Debug)]
pub struct RosterEntry {
    pub entry_id: String,
    pub project_id: Uuid,
    pub run_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub parent_session_id: Option<Uuid>,
    pub machine_id: Uuid,
    pub lifecycle_status: String,
    pub definition: Option<String>,
    pub status_line: Option<String>,
    pub provider: String,
    pub model: Option<String>,
    pub model_display_name: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub task: Option<RosterTask>,
    pub terminal_id: Option<Uuid>,
}

#[derive(Debug)]
pub struct RosterTask {
    pub id: Uuid,
    pub reference: String,
    pub title: String,
    pub claimed: bool,
}

impl AttentionStore {
    /// Load current roster facts and their attention under one published cursor.
    pub async fn roster(&self, scope: RosterScope) -> Result<AttentionRoster, DomainError> {
        self.roster_with_blocked_reasons(scope, false).await
    }

    pub(crate) async fn roster_with_blocked_reasons(
        &self,
        scope: RosterScope,
        include_blocked_reasons: bool,
    ) -> Result<AttentionRoster, DomainError> {
        let project = match scope {
            RosterScope::AllProjects => None,
            RosterScope::Project(id) => Some(id),
        };
        // Take the database snapshot after acquiring the cursor. Transitions hold
        // the same cursor through commit and publication, and independent identity
        // writers can commit while the read runs without splitting its DB view.
        let mut cursor = self.inner.cursor.lock().await;
        let (entries, ids, states, blocked_reasons_by_session) = self
            .inner
            .pool
            .read_snapshot(async |tx| {
                let entries: Vec<RosterEntry> = tx
                    .query_as(ROSTER_QUERY, &[&project, &&TERMINAL_OWNER_STATUSES[..]])
                    .await?;
                let mut ids = Vec::with_capacity(entries.len());
                for entry in &entries {
                    ids.push(entry.entry_id.clone());
                    if let (Some(_), Some(session)) = (entry.run_id, entry.session_id) {
                        ids.push(format!("session:{session}"));
                    }
                }
                ids.sort_unstable();
                ids.dedup();
                let states = load_snapshot_states(tx, Some(&ids)).await?;
                let blocked_reasons_by_session = if include_blocked_reasons && project.is_none() {
                    let rows = tx
                        .query(
                            "SELECT session_id, COALESCE(NULLIF(reason, ''), 'Attention required')
                             FROM attention_states
                             WHERE state = 'blocked' AND session_id IS NOT NULL",
                            &[],
                        )
                        .await?;
                    let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                    for row in rows {
                        let session_id = row.try_get(0).map_err(RowError::from)?;
                        let reason = row.try_get(1).map_err(RowError::from)?;
                        grouped.entry(session_id).or_default().insert(reason);
                    }
                    Some(grouped)
                } else {
                    None
                };
                Ok::<_, TransactionError>((entries, ids, states, blocked_reasons_by_session))
            })
            .await
            .map_err(DomainError::internal)?;
        Ok(AttentionRoster {
            snapshot: cursor.snapshot_view(states, Some(&ids), (self.inner.clock)()),
            entries,
            blocked_reasons_by_session,
        })
    }
}

impl FromRow for RosterEntry {
    fn from_row(row: &Row) -> Result<Self, RowError> {
        let task = match row.try_get("task_id")? {
            Some(id) => Some(RosterTask {
                id,
                reference: row.try_get("task_ref")?,
                title: row.try_get("task_title")?,
                claimed: row.try_get("task_claimed")?,
            }),
            None => None,
        };
        let status_line = match row.try_get::<_, Option<String>>("status_line")? {
            Some(line) => Some(line),
            None => row
                .try_get::<_, Option<&str>>("last_message")?
                .and_then(|message| message.lines().rev().map(str::trim).find(|s| !s.is_empty()))
                .map(str::to_owned),
        };
        Ok(Self {
            entry_id: row.try_get("entry_id")?,
            project_id: row.try_get("project_id")?,
            run_id: row.try_get("run_id")?,
            session_id: row.try_get("session_id")?,
            parent_session_id: row.try_get("parent_session_id")?,
            machine_id: row.try_get("machine_id")?,
            lifecycle_status: row.try_get("lifecycle_status")?,
            definition: row.try_get("definition")?,
            status_line,
            provider: row.try_get("provider")?,
            model: row.try_get("model")?,
            model_display_name: row.try_get("model_display_name")?,
            updated_at: row.try_get("updated_at")?,
            task,
            terminal_id: row.try_get("terminal_id")?,
        })
    }
}

const ROSTER_QUERY: &str = "
    WITH live_runs AS MATERIALIZED (
        SELECT run.id AS run_id, run.child_session_id AS session_id,
               COALESCE(child.project_id, parent.project_id) AS project_id,
               run.parent_session_id, run.machine_id,
               COALESCE(child.status, run.status) AS lifecycle_status,
               run.provider, run.model, run.updated_at, run.task_id, run.terminal_id,
               NULLIF(BTRIM(run.agent_name), '') AS definition
        FROM agent_runs run
        LEFT JOIN sessions child ON child.id = run.child_session_id
        JOIN sessions parent ON parent.id = run.parent_session_id
        WHERE run.status IN ('queued', 'running', 'pending')
          AND ($1::uuid IS NULL OR COALESCE(child.project_id, parent.project_id) = $1)
    ), subjects AS (
        SELECT * FROM live_runs
        UNION ALL
        SELECT NULL, seat.id, seat.project_id, seat.parent_session_id, seat.machine_id,
               seat.status, seat.source, seat.model, seat.updated_at, NULL, NULL, NULL
        FROM sessions seat
        WHERE seat.status = ANY($2::text[])
          AND ($1::uuid IS NULL OR seat.project_id = $1)
          AND NOT EXISTS (SELECT 1 FROM live_runs run WHERE run.session_id = seat.id)
    )
    SELECT CASE WHEN subject.run_id IS NULL THEN 'session:' || subject.session_id::text
                ELSE 'run:' || subject.run_id::text END AS entry_id,
           subject.run_id, subject.session_id, subject.project_id, subject.machine_id,
           parent.id AS parent_session_id, subject.lifecycle_status,
           subject.provider, subject.model, subject.updated_at, catalog.display_name AS model_display_name,
           seat.status_line, seat.last_assistant_content AS last_message,
           COALESCE(subject.definition,
               CASE WHEN jsonb_typeof(vars.variables->'_agent_type') = 'string'
                    THEN NULLIF(BTRIM(vars.variables->>'_agent_type'), '') END) AS definition,
           task.id AS task_id, task.title AS task_title, claimed.id IS NOT NULL AS task_claimed,
           COALESCE('#' || task.seq_num::text, LEFT(task.id::text, 8)) AS task_ref,
           terminal.id AS terminal_id
    FROM subjects subject
    LEFT JOIN sessions seat ON seat.id = subject.session_id AND seat.project_id = subject.project_id
    LEFT JOIN sessions parent ON parent.id = subject.parent_session_id
        AND parent.project_id = subject.project_id
    LEFT JOIN session_variables vars ON vars.session_id = seat.id
    LEFT JOIN LATERAL (
        SELECT owned.id
        FROM tasks owned
        WHERE owned.project_id = subject.project_id AND owned.claimed_by_session_id = seat.id
          AND owned.closed_at IS NULL
        ORDER BY (owned.id::text = vars.variables->>'active_task_id') DESC NULLS LAST,
                 owned.updated_at DESC, owned.id
        LIMIT 1
    ) claimed ON TRUE
    LEFT JOIN tasks task ON task.id = COALESCE(claimed.id, subject.task_id)
        AND task.project_id = subject.project_id
    LEFT JOIN LATERAL (
        SELECT candidate.id
        FROM terminals candidate
        WHERE candidate.project_id = subject.project_id AND candidate.backend = 'native'
          AND CASE WHEN subject.run_id IS NOT NULL THEN candidate.id = subject.terminal_id
                   ELSE candidate.state IN ('pending', 'live') AND (
                       candidate.session_id = seat.id OR (
                           candidate.session_id IS NULL AND candidate.agent_run_id IS NULL
                           AND seat.session_type = 'terminal'
                           AND candidate.id = CASE
                               WHEN replace(seat.terminal_context->>'gobby_terminal_id', '-', '')
                                    ~* '^[0-9a-f]{32}$'
                               THEN replace(seat.terminal_context->>'gobby_terminal_id', '-', '')::uuid
                           END
                       )
                   ) END
        ORDER BY (candidate.session_id = seat.id) DESC NULLS LAST,
                 candidate.updated_at DESC, candidate.id
        LIMIT 1
    ) terminal ON TRUE
    LEFT JOIN LATERAL (
        SELECT capability.display_name
        FROM provider_model_capabilities capability
        WHERE capability.provider = subject.provider
          AND (capability.canonical_model = subject.model OR capability.aliases ? subject.model)
        ORDER BY (capability.canonical_model = subject.model) DESC, capability.canonical_model
        LIMIT 1
    ) catalog ON TRUE
    WHERE subject.run_id IS NOT NULL OR terminal.id IS NOT NULL OR task.id IS NOT NULL
    ORDER BY entry_id
";
