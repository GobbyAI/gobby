//! The hub store behind the native rule driver.

use std::collections::BTreeSet;

use gobby_core::json::{CANONICAL, Json, dumps};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use gobby_tasks::detail::{ReadError, read_rule_task};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{BlockAuditRow, ClaimMerge, DriverError, DriverStore, ProjectRecord, project};

/// The hub store: `session_variables` and block rows in `workflow_audit_log`.
pub struct HubDriverStore<'p> {
    pool: &'p Pool,
    machine_id: Option<Uuid>,
    task_commit_presence_bound: bool,
}

impl<'p> HubDriverStore<'p> {
    pub fn new(pool: &'p Pool) -> Self {
        Self {
            pool,
            machine_id: None,
            task_commit_presence_bound: false,
        }
    }

    /// Bind the task-commit read for callers that explicitly enable it.
    pub fn with_task_commit_presence(mut self) -> Self {
        self.task_commit_presence_bound = true;
        self
    }

    /// Name the machine whose checkout roots the project read returns. Without one, no project
    /// is read.
    pub fn with_machine_id(mut self, machine_id: Uuid) -> Self {
        self.machine_id = Some(machine_id);
        self
    }

    /// task_claim_projection.py:29-113: rewrite the claim keys from the task rows the session
    /// owns. The rows are locked before `mutate_in` takes the variable lock and never while it
    /// is held, so a claim stored in between ends the transaction and retries with its row.
    async fn merge_claims(
        &self,
        session_id: Uuid,
        changes: &Map<String, Value>,
        claims: &ClaimMerge,
    ) -> Result<(), DriverError> {
        let mut keys: Vec<&str> = changes.keys().map(String::as_str).collect();
        keys.extend(["claimed_tasks", "task_claimed", "task_has_commits"]);
        let mut task_ids = claim_ids(changes);
        task_ids.extend(claim_ids(&self.load(session_id).await?));
        task_ids.extend(claims.observed_claim_task_id.clone());
        loop {
            let locked: Vec<&String> = task_ids.iter().collect();
            let uncovered = self
                .pool
                .transaction(None, async |txn| -> Result<_, SessionVariableError> {
                    let rows = txn
                        .query(LOCK_CLAIMS, &[&locked, &session_id.to_string()])
                        .await?;
                    let mut covered = task_ids.clone();
                    let mut owned = Map::new();
                    for row in rows {
                        let id: String = row.get(0);
                        covered.insert(id.clone());
                        if row.get(2) {
                            // :60: Python reads a zero seq_num as absent.
                            let label = match row.get::<_, Option<i32>>(1) {
                                Some(seq) if seq != 0 => format!("#{seq}"),
                                _ => id[..8].to_owned(),
                            };
                            owned.insert(id, Value::String(label));
                        }
                    }
                    mutate_in(txn, session_id, &keys, false, |variables| {
                        let current = claim_ids(variables);
                        if !current.is_subset(&covered) {
                            return (Some(current), false);
                        }
                        // :89-93: the stored selection survives the changes while it is still
                        // owned; with no claim state, a sole claim is the active one.
                        let mut active = variables
                            .get("active_task_id")
                            .and_then(Value::as_str)
                            .filter(|id| owned.contains_key(*id))
                            .map(str::to_owned);
                        if active.is_none() && owned.len() == 1 && current.is_empty() {
                            active = owned.keys().next().cloned();
                        }
                        variables.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
                        variables.insert("active_task_id".to_owned(), active.into());
                        variables.insert("task_claimed".to_owned(), (!owned.is_empty()).into());
                        if owned.is_empty() {
                            variables.insert("task_has_commits".to_owned(), false.into());
                        }
                        variables.insert("claimed_tasks".to_owned(), Value::Object(owned));
                        (None, true)
                    })
                    .await
                })
                .await
                .map_err(merge_error)?;
            match uncovered {
                Some(current) => task_ids.extend(current),
                None => return Ok(()),
            }
        }
    }
}

/// task_claim_projection.py:16-26 `_claim_ids`: a malformed id is not a claim.
fn claim_ids(variables: &Map<String, Value>) -> BTreeSet<String> {
    variables
        .get("claimed_tasks")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::keys)
        .filter_map(|id| Uuid::parse_str(id).ok())
        .map(|id| id.to_string())
        .collect()
}

/// hooks.py:62, :385-386, :864-865: a canceled statement (SQLSTATE 57014, psycopg
/// `QueryCanceled`) is a database timeout, which re-raises.
pub(super) fn statement_error(sqlstate: Option<&str>) -> DriverError {
    match sqlstate {
        Some("57014") => DriverError::DeadlineExceeded,
        _ => DriverError::SeamUnavailable,
    }
}

fn merge_error(error: SessionVariableError) -> DriverError {
    match error {
        SessionVariableError::Transaction(TransactionError::Server(error)) => {
            statement_error(error.code().map(|code| code.code()))
        }
        _ => DriverError::SeamUnavailable,
    }
}

const LOAD_VARIABLES: &str =
    "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid";
/// task_claim_projection.py:53-55. `tasks.id` sorts by uuid; a bare `id` would name the text
/// output column.
const LOCK_CLAIMS: &str = "SELECT id::text, seq_num, \
     claimed_by_session_id IS NOT DISTINCT FROM $2::text::uuid AND closed_at IS NULL \
     FROM tasks WHERE id = ANY($1::text[]::uuid[]) OR claimed_by_session_id = $2::text::uuid \
     ORDER BY tasks.id FOR UPDATE";
const INSERT_BLOCK: &str = "INSERT INTO workflow_audit_log (session_id, step, event_type, rule_id, \
     result, tool_name, condition, reason) \
     VALUES ($1::text::uuid, $2, 'rule_eval', $3, 'block', $4, $5, $6)";

impl DriverStore for HubDriverStore<'_> {
    fn project(&self, project_id: Uuid) -> BoxFut<'_, Result<Option<ProjectRecord>, DriverError>> {
        Box::pin(project::read(self.pool, self.machine_id, project_id))
    }

    fn target_task_commit_presence(
        &self,
        project_id: Uuid,
        task_id: Uuid,
    ) -> BoxFut<'_, Result<Option<bool>, DriverError>> {
        Box::pin(async move {
            if !self.task_commit_presence_bound {
                return Ok(None);
            }
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let task = read_rule_task(&client, &task_id.to_string(), Some(project_id))
                .await
                .map_err(|error| match error {
                    ReadError::Database(error) => {
                        statement_error(error.code().map(|code| code.code()))
                    }
                    _ => DriverError::SeamUnavailable,
                })?;
            Ok(task.map(|task| task.has_linked_commits))
        })
    }

    fn load(&self, session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(async move {
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let row = client
                .query_opt(LOAD_VARIABLES, &[&session_id.to_string()])
                .await
                .map_err(|error| statement_error(error.code().map(|code| code.code())))?;
            let Some(row) = row else {
                return Ok(Map::new());
            };
            match serde_json::from_str(&row.get::<_, String>(0)) {
                Ok(Value::Object(variables)) => Ok(variables),
                Ok(_) => Ok(Map::new()),
                Err(_) => Err(DriverError::SeamUnavailable),
            }
        })
    }

    /// state_manager.py:563-574 `merge_variables`: a merge that reconciles or carries an observed
    /// claim projects the owned claims; any other is the scoped update under the session's lock.
    fn merge<'a>(
        &'a self,
        session_id: Uuid,
        changes: &'a Map<String, Value>,
        claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if claims.reconcile || claims.observed_claim_task_id.is_some() {
                return self.merge_claims(session_id, changes, claims).await;
            }
            let keys: Vec<&str> = changes.keys().map(String::as_str).collect();
            let lock = SessionVariableMutation { session_id };
            self.pool
                .transaction(Some(&lock), async |txn| {
                    mutate_in(txn, session_id, &keys, false, |variables| {
                        variables.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
                        ((), true)
                    })
                    .await
                })
                .await
                .map_err(merge_error)
        })
    }

    fn audit<'a>(
        &'a self,
        session_id: Uuid,
        step: &'a str,
        tool_name: &'a str,
        rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let id = session_id.to_string();
            for row in rows {
                let condition = match row.condition {
                    None => "-".to_owned(),
                    Some(value) => match dumps(&Json::from(value), CANONICAL) {
                        Ok(encoded) => encoded,
                        Err(error) => {
                            tracing::warn!("Workflow audit condition encoding failed: {error:?}");
                            continue;
                        }
                    },
                };
                let written = match self.pool.get().await {
                    Ok(client) => client
                        .execute(
                            INSERT_BLOCK,
                            &[
                                &id,
                                &step,
                                &row.rule_name,
                                &tool_name,
                                &condition,
                                &row.reason,
                            ],
                        )
                        .await
                        .map(drop)
                        .map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                if let Err(error) = written {
                    // block_audit.py:62-63.
                    tracing::warn!("Workflow block audit failed: {error}");
                }
            }
        })
    }
}
