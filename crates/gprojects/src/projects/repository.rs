//! The rows the project reads are built from.

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::project::PERSONAL_PROJECT_ID;
use uuid::Uuid;

/// Which projects a read returns.
#[derive(Clone, Copy)]
pub enum Selection {
    /// Every visible project that is not deleted.
    Live,
    /// [`Selection::Live`], led by the personal project when that one is deleted.
    LiveAndPersonal,
    /// One project that is not deleted, visible or not.
    One(Uuid),
}

/// The machine whose checkouts a read returns.
#[derive(Clone, Copy)]
pub struct CheckoutMachine {
    /// `None` when the daemon's own machine is unknown, which has no checkouts.
    pub id: Option<Uuid>,
    /// Whether a project without a checkout there is left out.
    pub required: bool,
}

pub struct Checkout {
    pub machine_id: String,
    pub root_path: String,
}

/// A project with its counts and checkout. Each time is UTC and carries no offset.
pub struct ProjectRow {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
    pub session_count: i64,
    pub open_task_count: i64,
    pub last_activity_at: Option<String>,
    pub checkout: Option<Checkout>,
}

/// `column` as Python's `isoformat` writes it, which leaves out zero microseconds.
fn time(column: &str) -> String {
    format!(
        "replace(to_char({column} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US'), \
         '.000000', '')"
    )
}

/// The selected projects by name. The statuses are Python's `LIVE_SESSION_STATUS_ORDER`.
pub async fn projects(
    pool: &Pool,
    selection: Selection,
    machine: CheckoutMachine,
) -> Result<Vec<ProjectRow>, TransactionError> {
    const VISIBLE: &str = "p.name NOT IN ('_orphaned', '_migrated', '_global')";
    let (selected, project) = match selection {
        Selection::Live => (format!("p.deleted_at IS NULL AND {VISIBLE}"), None),
        Selection::LiveAndPersonal => (
            format!("(p.deleted_at IS NULL OR p.id = '{PERSONAL_PROJECT_ID}') AND {VISIBLE}"),
            None,
        ),
        Selection::One(id) => ("p.deleted_at IS NULL".to_owned(), Some(id)),
    };
    let statement = format!(
        "SELECT p.id::text, p.name, {}, {}, {}, \
         coalesce(s.live, 0), coalesce(t.open, 0), {}, c.machine_id::text, c.root_path \
         FROM projects p \
         LEFT JOIN (SELECT project_id, max(updated_at) AS last_activity, \
             count(*) FILTER (WHERE status IN ('active', 'paused', 'waiting', 'idle', \
                 'interrupted', 'awaiting_input', 'awaiting_approval', 'awaiting_handoff')) AS live \
             FROM sessions GROUP BY project_id) s ON s.project_id = p.id \
         LEFT JOIN (SELECT project_id, count(*) AS open \
             FROM tasks WHERE closed_at IS NULL GROUP BY project_id) t ON t.project_id = p.id \
         LEFT JOIN project_checkouts c ON c.project_id = p.id AND c.machine_id = $1 \
         WHERE {selected} AND ($3::uuid IS NULL OR p.id = $3) \
         AND (c.machine_id IS NOT NULL OR NOT $2) \
         ORDER BY p.deleted_at IS NULL, p.name",
        time("p.created_at"),
        time("p.updated_at"),
        time("p.deleted_at"),
        time("s.last_activity"),
    );
    let rows = pool
        .get()
        .await?
        .query(&statement, &[&machine.id, &machine.required, &project])
        .await?;
    rows.iter()
        .map(|row| {
            let checkout = match (row.try_get(8)?, row.try_get(9)?) {
                (Some(machine_id), Some(root_path)) => Some(Checkout {
                    machine_id,
                    root_path,
                }),
                _ => None,
            };
            Ok(ProjectRow {
                id: row.try_get(0)?,
                name: row.try_get(1)?,
                created_at: row.try_get(2)?,
                updated_at: row.try_get(3)?,
                deleted_at: row.try_get(4)?,
                session_count: row.try_get(5)?,
                open_task_count: row.try_get(6)?,
                last_activity_at: row.try_get(7)?,
                checkout,
            })
        })
        .collect()
}

/// The user who owns the machine, when the machine exists.
pub async fn machine_owner(pool: &Pool, id: Uuid) -> Result<Option<String>, TransactionError> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT owner_user_id::text FROM machines WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}
