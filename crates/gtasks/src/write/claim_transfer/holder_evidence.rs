//! The holder's stored checkout evidence: read before any lock, judged by the probe, and
//! compared again under the transfer lock.
//!
//! The evidence is every row the probe's verdict rests on: the holder's session (project and
//! workspace) on this machine, its edit ledgers and claimed tasks, the project's checkout on
//! this machine, the project's registered worktrees and clones here with whether each task is a
//! leaf, and every worktree registered under one of the holder's recorded roots that the probe
//! could treat as that root's registration. The root spellings are resolved on disk before any
//! transaction; [`HolderEvidence::holds`] rereads the same rows with the same spellings in one
//! statement and never touches the disk.
//!
//! The reread holds every row it reads `FOR SHARE NOWAIT`. A row held by another writer fails
//! the reread, which then answers false: it never waits on a row and never skips one. A task's
//! leafness is observed and not locked. A registration inserted after the reread is ordered
//! after the transfer, which writes nothing it reads.

use gobby_core::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use serde_json::{Map, Value};
use tokio_postgres::Row;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::FromSql;
use uuid::Uuid;

use crate::commits::normalize_checkout_root;
use crate::write::WriteError;

/// The variables the probe reads: the three edit ledgers and the claimed tasks.
const LEDGERS: [&str; 4] = [
    "task_edited_file_checkouts",
    "task_edited_file_checkouts_history",
    "task_edited_files",
    "claimed_tasks",
];

/// The ledgers that record a root for each attributed file.
const ROOTED: [&str; 2] = [
    "task_edited_file_checkouts",
    "task_edited_file_checkouts_history",
];

/// What the holder's stored rows said about its checkout of one task when they were read.
#[derive(Debug, Clone, PartialEq)]
pub struct HolderEvidence {
    holder: String,
    task_id: String,
    /// The holder session and this machine, when both are ids.
    ids: Option<(Uuid, Uuid)>,
    /// Every spelling of a recorded root whose registrations the evidence holds.
    keys: Vec<String>,
    /// `None` when no session of this machine has the holder's id.
    stored: Option<Stored>,
}

#[derive(Debug, Clone, PartialEq)]
struct Stored {
    project: Uuid,
    workspace: Option<String>,
    primary: Option<String>,
    /// The [`LEDGERS`] entries, or the whole value when it is not an object.
    variables: Value,
    /// `[path, task, leaf]` for each registered worktree and clone of the project here.
    owners: Value,
    /// `[path, here, status]` for each worktree registered under one of the keys.
    aliases: Value,
}

impl HolderEvidence {
    /// The evidence for `holder`'s checkout of `task_id` on `machine`, read before any lock. A
    /// session that is missing or on another machine is evidence too; the probe judges it.
    pub async fn read(
        pool: &Pool,
        machine: &str,
        holder: &str,
        task_id: &str,
    ) -> Result<Self, WriteError> {
        let ids = Uuid::parse_str(holder)
            .ok()
            .zip(Uuid::parse_str(machine).ok());
        let mut evidence = Self {
            holder: holder.to_owned(),
            task_id: task_id.to_owned(),
            ids,
            keys: Vec::new(),
            stored: None,
        };
        let Some((session, machine)) = ids else {
            return Ok(evidence);
        };
        let first = pool
            .transaction(None, async |tx| {
                observe(tx, session, machine, &[], "").await
            })
            .await?;
        evidence.keys = first
            .as_ref()
            .map(|first| keys(first, task_id))
            .unwrap_or_default();
        let keys = &evidence.keys;
        evidence.stored = pool
            .transaction(None, async |tx| {
                observe(tx, session, machine, keys, "").await
            })
            .await?;
        Ok(evidence)
    }

    /// Whether every row still says what [`Self::read`] read, each held `FOR SHARE` until `tx`
    /// ends. A row another writer holds answers false, and `tx` must then roll back.
    pub(super) async fn holds(&self, tx: &Transaction<'_>) -> Result<bool, WriteError> {
        let Some((session, machine)) = self.ids else {
            return Ok(true);
        };
        match observe(tx, session, machine, &self.keys, "FOR SHARE NOWAIT").await {
            Ok(now) => Ok(now == self.stored),
            Err(TransactionError::Server(error))
                if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The holder as the transfer named it.
    pub fn holder(&self) -> &str {
        &self.holder
    }

    /// The task as the transfer named it.
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// The holder's project, when a session of this machine has the holder's id.
    pub fn project(&self) -> Option<Uuid> {
        self.stored.as_ref().map(|stored| stored.project)
    }

    /// Where files recorded without a root belong: the workspace, else the project's checkout.
    pub fn workspace(&self) -> Option<&str> {
        self.stored.as_ref().and_then(Stored::workspace)
    }

    /// The project's checkout root on this machine, as its row spells it.
    pub fn primary(&self) -> Option<&str> {
        self.stored.as_ref()?.primary.as_deref()
    }

    /// The holder's edit ledgers and claimed tasks, `Null` when it has no variables.
    pub fn variables(&self) -> &Value {
        self.stored
            .as_ref()
            .map_or(&Value::Null, |stored| &stored.variables)
    }

    /// Each registered worktree and clone path of the project on this machine, with its task
    /// when that task is a leaf.
    pub fn owners(&self) -> Vec<(String, Option<String>)> {
        rows(self.stored.as_ref().map(|stored| &stored.owners))
            .filter_map(|row| {
                let path = row.first()?.as_str()?.to_owned();
                let leaf = row.get(2)?.as_bool()?;
                let task = row.get(1)?.as_str().filter(|_| leaf).map(str::to_owned);
                Some((path, task))
            })
            .collect()
    }

    /// For each worktree registered under one of `spellings`, whether it is this machine's
    /// row being deleted. `None` when the evidence does not hold every spelling.
    pub fn aliases(&self, spellings: &[&str]) -> Option<Vec<bool>> {
        let stored = self.stored.as_ref()?;
        if !spellings
            .iter()
            .all(|spelling| self.keys.iter().any(|key| key == spelling))
        {
            return None;
        }
        rows(Some(&stored.aliases))
            .filter(|row| {
                row.first()
                    .and_then(Value::as_str)
                    .is_some_and(|path| spellings.contains(&path))
            })
            .map(|row| {
                let here = row.get(1)?.as_bool()?;
                Some(here && row.get(2).and_then(Value::as_str) == Some("deleting"))
            })
            .collect()
    }
}

impl Stored {
    fn workspace(&self) -> Option<&str> {
        self.workspace
            .as_deref()
            .filter(|workspace| !workspace.is_empty())
            .or(self.primary.as_deref())
    }
}

/// The array rows of a stored JSON array.
fn rows(value: Option<&Value>) -> impl Iterator<Item = &Vec<Value>> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
}

/// The spellings the probe looks registrations up by: each root the task's rooted ledgers
/// record, and the workspace, normalized, then normalized again.
fn keys(stored: &Stored, task_id: &str) -> Vec<String> {
    let recorded = ROOTED
        .iter()
        .filter_map(|ledger| stored.variables.get(ledger)?.get(task_id)?.as_object())
        .flat_map(|roots| roots.keys().map(String::as_str));
    let mut keys = Vec::new();
    for raw in recorded.chain(stored.workspace()) {
        let Some(root) = normalize_checkout_root(raw) else {
            continue;
        };
        keys.extend(normalize_checkout_root(&root));
        keys.push(root);
    }
    keys.sort();
    keys.dedup();
    keys
}

/// The holder's evidence in one statement, every row read with `lock`.
async fn observe(
    tx: &Transaction<'_>,
    session: Uuid,
    machine: Uuid,
    keys: &[String],
    lock: &str,
) -> Result<Option<Stored>, TransactionError> {
    let sql = format!(
        "WITH s AS (SELECT project_id, workspace_path FROM sessions
                    WHERE id = $1 AND machine_id = $2 {lock}),
              v AS (SELECT variables FROM session_variables WHERE session_id = $1 {lock}),
              c AS (SELECT root_path FROM project_checkouts
                    WHERE machine_id = $2 AND project_id = (SELECT project_id FROM s) {lock}),
              w AS (SELECT worktree_path AS path, task_id FROM worktrees
                    WHERE machine_id = $2 AND project_id = (SELECT project_id FROM s)
                      AND status IS DISTINCT FROM 'deleting' {lock}),
              k AS (SELECT clone_path AS path, task_id FROM clones
                    WHERE machine_id = $2 AND project_id = (SELECT project_id FROM s)
                      AND status IS DISTINCT FROM 'cleanup' {lock}),
              a AS (SELECT worktree_path AS path, machine_id = $2 AS here, status FROM worktrees
                    WHERE worktree_path = ANY($3)
                      AND (machine_id <> $2 OR project_id = (SELECT project_id FROM s)) {lock})
         SELECT (SELECT project_id FROM s), (SELECT workspace_path FROM s),
                (SELECT variables FROM v), (SELECT root_path FROM c),
                (SELECT COALESCE(jsonb_agg(jsonb_build_array(o.path, o.task_id::text,
                            COALESCE(t.task_type <> 'epic' AND NOT EXISTS (
                                SELECT 1 FROM tasks child WHERE child.parent_task_id = t.id),
                            false))
                        ORDER BY o.path, o.task_id::text), '[]'::jsonb)
                 FROM (SELECT path, task_id FROM w UNION ALL SELECT path, task_id FROM k) o
                 LEFT JOIN tasks t ON t.id = o.task_id),
                (SELECT COALESCE(jsonb_agg(jsonb_build_array(path, here, status)
                        ORDER BY path, here, status), '[]'::jsonb) FROM a)"
    );
    let row = tx.query_one(&sql, &[&session, &machine, &keys]).await?;
    let Some(project) = get::<Option<Uuid>>(&row, 0)? else {
        return Ok(None);
    };
    Ok(Some(Stored {
        project,
        workspace: get(&row, 1)?,
        variables: ledgers(get(&row, 2)?),
        primary: get(&row, 3)?,
        owners: get(&row, 4)?,
        aliases: get(&row, 5)?,
    }))
}

fn get<'a, T: FromSql<'a>>(row: &'a Row, idx: usize) -> Result<T, TransactionError> {
    row.try_get(idx)
        .map_err(|error| RowError::from(error).into())
}

/// The [`LEDGERS`] entries of the holder's variables. A value that is not an object is kept
/// whole, so the probe still sees its shape.
fn ledgers(variables: Option<Value>) -> Value {
    match variables {
        None => Value::Null,
        Some(Value::Object(all)) => Value::Object(
            LEDGERS
                .iter()
                .filter_map(|key| Some(((*key).to_owned(), all.get(*key)?.clone())))
                .collect::<Map<_, _>>(),
        ),
        Some(other) => other,
    }
}
