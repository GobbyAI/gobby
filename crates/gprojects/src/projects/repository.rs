//! The rows the project reads are built from.

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::project::PERSONAL_PROJECT_ID;
use uuid::Uuid;

pub(super) struct HubProject {
    pub id: String,
    pub name: String,
    pub task_count: i64,
    pub session_count: i64,
}

/// The hub counts all tasks and sessions, unlike the HTTP inventory's live and open counts.
pub(super) async fn hub_projects(pool: &Pool) -> Result<Vec<HubProject>, TransactionError> {
    let rows = pool
        .transaction(None, async |tx| {
            tx.query(
                "SELECT p.id::text, p.name, COALESCE(t.task_count, 0), COALESCE(s.session_count, 0)
                 FROM projects p
                 LEFT JOIN (SELECT project_id, COUNT(*) AS task_count
                     FROM tasks GROUP BY project_id) t ON t.project_id = p.id
                 LEFT JOIN (SELECT project_id, COUNT(*) AS session_count
                     FROM sessions GROUP BY project_id) s ON s.project_id = p.id
                 WHERE p.deleted_at IS NULL
                 ORDER BY p.name",
                &[],
            )
            .await
        })
        .await?;
    rows.iter()
        .map(|row| {
            Ok(HubProject {
                id: row.try_get(0)?,
                name: row.try_get(1)?,
                task_count: row.try_get(2)?,
                session_count: row.try_get(3)?,
            })
        })
        .collect()
}

/// Archive a project whose row the caller has locked, releasing its checkouts.
pub(super) async fn archive_project(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<(), TransactionError> {
    tx.execute(
        "UPDATE projects SET deleted_at = now(), updated_at = now() WHERE id = $1",
        &[&id],
    )
    .await?;
    tx.execute(
        "DELETE FROM project_checkouts WHERE project_id = $1",
        &[&id],
    )
    .await?;
    Ok(())
}

pub(super) struct ArchiveState {
    pub name: String,
    pub archived: bool,
    pub has_checkouts: bool,
}

pub(super) async fn archive_state(
    pool: &Pool,
    id: Uuid,
) -> Result<Option<ArchiveState>, TransactionError> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT p.name, p.deleted_at IS NOT NULL,
                    EXISTS (SELECT FROM project_checkouts c WHERE c.project_id = p.id)
             FROM projects p WHERE p.id = $1",
            &[&id],
        )
        .await?;
    row.map(|row| {
        Ok(ArchiveState {
            name: row.try_get(0)?,
            archived: row.try_get(1)?,
            has_checkouts: row.try_get(2)?,
        })
    })
    .transpose()
}

pub(super) enum CheckoutWrite {
    Inserted,
    Existing,
    Rebound,
    OtherRoot(String),
    RootTaken,
    Overlay,
}

/// Shared hub transaction for local and admitted foreign checkouts. `root` is a
/// machine-local selector, so this persistence boundary does not open it.
pub(super) async fn write_checkout(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
    root: &str,
    rebind: bool,
) -> Result<CheckoutWrite, TransactionError> {
    if tx
        .query_opt(
            "SELECT 1 FROM worktrees WHERE machine_id = $1 AND worktree_path = $2
             UNION ALL SELECT 1 FROM clones WHERE machine_id = $1 AND clone_path = $2
             LIMIT 1",
            &[&machine, &root],
        )
        .await?
        .is_some()
    {
        return Ok(CheckoutWrite::Overlay);
    }
    let inserted = tx
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            &[&machine, &project, &root],
        )
        .await?;
    if inserted == 1 {
        if rebind
            && tx
                .query_opt(
                    "SELECT 1 FROM code_indexed_project_states
                     WHERE machine_id = $1 AND project_id = $2 AND root_path <> $3",
                    &[&machine, &project, &root],
                )
                .await?
                .is_some()
        {
            clear_index(tx, machine, project).await?;
        }
        return Ok(CheckoutWrite::Inserted);
    }
    let Some(existing) = tx
        .query_opt(
            "SELECT root_path FROM project_checkouts
             WHERE machine_id = $1 AND project_id = $2 FOR UPDATE",
            &[&machine, &project],
        )
        .await?
    else {
        return Ok(CheckoutWrite::RootTaken);
    };
    let existing: String = existing.try_get(0)?;
    if existing == root {
        return Ok(CheckoutWrite::Existing);
    }
    if !rebind {
        return Ok(CheckoutWrite::OtherRoot(existing));
    }
    tx.execute(
        "UPDATE project_checkouts SET root_path = $3, updated_at = now()
         WHERE machine_id = $1 AND project_id = $2",
        &[&machine, &project, &root],
    )
    .await?;
    clear_index(tx, machine, project).await?;
    Ok(CheckoutWrite::Rebound)
}

async fn clear_index(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
) -> Result<(), TransactionError> {
    tx.execute(
        "DELETE FROM code_indexed_file_states WHERE machine_id = $1 AND project_id = $2",
        &[&machine, &project],
    )
    .await?;
    tx.execute(
        "DELETE FROM code_indexed_project_states WHERE machine_id = $1 AND project_id = $2",
        &[&machine, &project],
    )
    .await?;
    Ok(())
}

/// Which projects a read returns.
#[derive(Clone, Copy)]
pub enum Selection {
    /// Every visible project that is not deleted.
    Live,
    /// Every visible project, led by the deleted ones.
    LiveAndDeleted,
    /// [`Selection::Live`], led by the personal project when that one is deleted.
    LiveAndPersonal,
    /// One project that is not deleted, visible or not.
    One(Uuid),
    /// One project, retaining the deleted personal project in file inventory.
    #[cfg(unix)]
    OneIncludingPersonal(Uuid),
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
    read_projects(ProjectRead::Pool(pool), selection, machine).await
}

#[cfg(unix)]
pub(super) async fn projects_in(
    tx: &Transaction<'_>,
    selection: Selection,
    machine: CheckoutMachine,
) -> Result<Vec<ProjectRow>, TransactionError> {
    read_projects(ProjectRead::Transaction(tx), selection, machine).await
}

enum ProjectRead<'a> {
    Pool(&'a Pool),
    #[cfg(unix)]
    Transaction(&'a Transaction<'a>),
}

async fn read_projects(
    source: ProjectRead<'_>,
    selection: Selection,
    machine: CheckoutMachine,
) -> Result<Vec<ProjectRow>, TransactionError> {
    const VISIBLE: &str = "p.name NOT IN ('_orphaned', '_migrated', '_global')";
    let (selected, project) = match selection {
        Selection::Live => (format!("p.deleted_at IS NULL AND {VISIBLE}"), None),
        Selection::LiveAndDeleted => (VISIBLE.to_owned(), None),
        Selection::LiveAndPersonal => (
            format!("(p.deleted_at IS NULL OR p.id = '{PERSONAL_PROJECT_ID}') AND {VISIBLE}"),
            None,
        ),
        Selection::One(id) => ("p.deleted_at IS NULL".to_owned(), Some(id)),
        #[cfg(unix)]
        Selection::OneIncludingPersonal(id) => (
            format!("(p.deleted_at IS NULL OR p.id = '{PERSONAL_PROJECT_ID}')"),
            Some(id),
        ),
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
    let rows = match source {
        ProjectRead::Pool(pool) => {
            pool.get()
                .await?
                .query(&statement, &[&machine.id, &machine.required, &project])
                .await?
        }
        #[cfg(unix)]
        ProjectRead::Transaction(tx) => {
            tx.query(&statement, &[&machine.id, &machine.required, &project])
                .await?
        }
    };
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
