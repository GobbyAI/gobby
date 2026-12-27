//! Task annotation writes: artifact pointers, description sections and declared
//! affected files (src/gobby/storage/tasks/_artifacts.py:114-311,
//! src/gobby/mcp_proxy/tools/tasks/_artifacts.py:104-274,
//! src/gobby/storage/task_affected_files.py:90-118).
//!
//! Each entry point runs in one fenced `Pool::transaction`: a refusal or a failed
//! statement commits nothing, and a write under a revoked lease refuses before
//! any statement runs. The `*_claimed` entry points check the caller's claim
//! authority first inside that same transaction, so a claim committed while the
//! write waits on the task row refuses it.

use gobby_core::admission::{is_py_space, py_strip};
use gobby_core::postgres_pool::{LockTarget, Pool, RowError, Transaction, TransactionError};
use serde_json::{Map, Value};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::claims::{ClaimAuthorityRefusal, ClaimedTransition, require_claim_authority_locked};
use super::{WriteError, column};
use crate::files::{
    ARTIFACT_BOOL_FIELD, ARTIFACT_INT_FIELDS, ARTIFACT_TEXT_FIELDS, ARTIFACTS_SELECT,
    artifact_payload,
};

/// The isolation artifact family `clear_isolation_pair` clears
/// (`worktree_path`, `worktree_id` or `clone_path`, `clone_id`, each with
/// `base_commit_sha`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationFamily {
    Worktree,
    Clone,
}

/// Python's `TaskLifecycleMutation`: serializes lifecycle edits of one task
/// (src/gobby/storage/hub/protocol.py:197, key at postgres_pool.py:907-908).
struct TaskLifecycleMutation<'a>(&'a str);

impl LockTarget for TaskLifecycleMutation<'_> {
    fn priority(&self) -> i32 {
        450
    }

    fn keys(&self) -> Vec<String> {
        vec![format!("task_lifecycle:{}", self.0)]
    }
}

/// Artifact columns stored as `uuid`.
const UUID_FIELDS: [&str; 5] = [
    "worktree_id",
    "clone_id",
    "integration_workspace_id",
    "integration_clone_id",
    "expansion_run_id",
];

/// Set every artifact field in `fields` on `task_id`'s `task_artifacts` row,
/// creating the row when absent, as one atomic write.
///
/// The whole batch is validated against the merged row before anything is
/// written: an unknown field name is `WriteError::Invalid` with Python's text,
/// and a violated pair, exclusivity, base or rounds rule is
/// `WriteError::ArtifactConstraint` with Python's predicate and message. A batch
/// that mixes valid and invalid fields therefore leaves the row unchanged.
/// Success returns the artifact payload in `files::get_artifacts`' shape.
pub async fn set_artifacts_atomic(
    pool: &Pool,
    task_id: &str,
    fields: &Map<String, Value>,
) -> Result<Map<String, Value>, WriteError> {
    pool.transaction(None, async |tx| set_artifacts_in(tx, task_id, fields).await)
        .await
}

/// Clear one isolation family with its base commit, keeping every other field.
pub async fn clear_isolation_pair(
    pool: &Pool,
    task_id: &str,
    family: IsolationFamily,
) -> Result<Map<String, Value>, WriteError> {
    set_artifacts_atomic(pool, task_id, &isolation_fields(family)).await
}

/// A write by `caller` to `task_id` in `project_id`, admitted by Python's
/// `require_claim_authority` rule. `caller` is none for a verified call without a session.
pub(crate) struct ClaimedWrite {
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub caller: Option<Uuid>,
    pub current_machine: Uuid,
}

/// Why a claimed write wrote nothing: the claim refused the caller, or the write failed.
#[derive(Debug)]
pub(crate) enum ClaimedWriteError {
    Refused(ClaimAuthorityRefusal),
    Write(WriteError),
}

impl From<WriteError> for ClaimedWriteError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

impl From<TransactionError> for ClaimedWriteError {
    fn from(error: TransactionError) -> Self {
        Self::Write(error.into())
    }
}

/// The source of a `set_affected_files` batch (Python's `AnnotationSource` minus `hypothesis`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeclaredSource {
    Manual,
    Expansion,
    Observed,
}

/// [`set_artifacts_atomic`] under the caller's claim authority.
pub(crate) async fn set_artifacts_claimed(
    pool: &Pool,
    write: &ClaimedWrite,
    fields: &Map<String, Value>,
) -> Result<Map<String, Value>, ClaimedWriteError> {
    claimed(pool, write, async |tx, task_id| {
        set_artifacts_in(tx, task_id, fields).await
    })
    .await
}

/// [`clear_isolation_pair`] under the caller's claim authority.
pub(crate) async fn clear_isolation_claimed(
    pool: &Pool,
    write: &ClaimedWrite,
    family: IsolationFamily,
) -> Result<Map<String, Value>, ClaimedWriteError> {
    set_artifacts_claimed(pool, write, &isolation_fields(family)).await
}

/// [`append_description_section`] under the caller's claim authority, which is checked
/// before the heading, as Python orders them. It takes the append's locks before the task row,
/// in the order [`append_description_section`] takes them.
pub(crate) async fn append_section_claimed(
    pool: &Pool,
    write: &ClaimedWrite,
    heading: &str,
    body: &str,
) -> Result<bool, ClaimedWriteError> {
    let task_id = write.task_id.to_string();
    pool.transaction(None, async |tx| {
        lock_append(tx, &task_id).await?;
        authorize(tx, write).await?;
        Ok(append_in(tx, &task_id, heading, body).await?)
    })
    .await
}

/// `set_affected_files` under the caller's claim authority: `manual` replaces the declared
/// scope as [`replace_declared_files`] does; `expansion` and `observed` replace only their own
/// rows, and a path another source already holds is kept there and left out of the answer
/// (Python's `set_files`, `storage/task_affected_files.py:57-88`).
pub(crate) async fn set_affected_files_claimed(
    pool: &Pool,
    write: &ClaimedWrite,
    files: &[String],
    source: DeclaredSource,
) -> Result<Vec<String>, ClaimedWriteError> {
    claimed(pool, write, async |tx, task_id| match source {
        DeclaredSource::Manual => replace_declared_in(tx, task_id, files).await,
        DeclaredSource::Expansion => set_source_files_in(tx, task_id, files, "expansion").await,
        DeclaredSource::Observed => set_source_files_in(tx, task_id, files, "observed").await,
    })
    .await
}

/// Run `body` in one transaction after the claim authority check, its first lock. A refusal
/// is an `Err`, so the transaction rolls back.
async fn claimed<T>(
    pool: &Pool,
    write: &ClaimedWrite,
    body: impl AsyncFnOnce(&Transaction<'_>, &str) -> Result<T, WriteError>,
) -> Result<T, ClaimedWriteError> {
    let task_id = write.task_id.to_string();
    pool.transaction(None, async |tx| {
        authorize(tx, write).await?;
        Ok(body(tx, &task_id).await?)
    })
    .await
}

/// Check the caller's claim authority under the task row lock, taking [`ClaimedTransition`]
/// unless it is already held.
async fn authorize(tx: &Transaction<'_>, write: &ClaimedWrite) -> Result<(), ClaimedWriteError> {
    require_claim_authority_locked(
        tx,
        write.project_id,
        write.task_id,
        write.caller,
        write.current_machine,
    )
    .await?
    .map_err(ClaimedWriteError::Refused)
}

/// The locks both append entry points take before the task row, in one order:
/// [`ClaimedTransition`], which the claim authority check takes first, then the task's
/// lifecycle lock. Either path taking the row before the lifecycle lock would deadlock the
/// other.
async fn lock_append(tx: &Transaction<'_>, task_id: &str) -> Result<(), TransactionError> {
    tx.acquire_lock(&ClaimedTransition).await?;
    tx.acquire_lock(&TaskLifecycleMutation(task_id)).await
}

fn isolation_fields(family: IsolationFamily) -> Map<String, Value> {
    let (path, id) = match family {
        IsolationFamily::Worktree => ("worktree_path", "worktree_id"),
        IsolationFamily::Clone => ("clone_path", "clone_id"),
    };
    [path, id, "base_commit_sha"]
        .into_iter()
        .map(|key| (key.to_owned(), Value::Null))
        .collect()
}

pub(super) async fn set_artifacts_in(
    tx: &Transaction<'_>,
    task_id: &str,
    fields: &Map<String, Value>,
) -> Result<Map<String, Value>, WriteError> {
    let fields = coerce(fields)?;
    require_task(tx, task_id).await?;
    tx.execute(
        "INSERT INTO task_artifacts (task_id) VALUES ($1::text::uuid)
         ON CONFLICT (task_id) DO NOTHING",
        &[&task_id],
    )
    .await?;
    let current = read_artifacts(tx, task_id, true).await?;
    let mut next = current.clone();
    next.extend(
        fields
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    validate_constraints(&next)?;
    enforce_isolation_base(&current, &fields, &next)?;
    write_artifacts(tx, task_id, &next).await?;
    read_artifacts(tx, task_id, false).await
}

/// Append `## {heading}` with `body` to the task description unless a section
/// with that heading already exists; returns whether it appended.
///
/// A blank heading is `WriteError::Invalid("heading must not be blank")`; a
/// missing task is `WriteError::NotFound`. Concurrent appends to one task
/// serialize on its lifecycle lock and its row, so both land.
pub async fn append_description_section(
    pool: &Pool,
    task_id: &str,
    heading: &str,
    body: &str,
) -> Result<bool, WriteError> {
    pool.transaction(None, async |tx| {
        lock_append(tx, task_id).await?;
        append_in(tx, task_id, heading, body).await
    })
    .await
}

/// The append, run after [`lock_append`]; the only lock it takes is the task row.
async fn append_in(
    tx: &Transaction<'_>,
    task_id: &str,
    heading: &str,
    body: &str,
) -> Result<bool, WriteError> {
    let heading = py_strip(heading);
    if heading.is_empty() {
        return Err(WriteError::Invalid("heading must not be blank".into()));
    }
    let section = format!("## {heading}\n{}\n", body.trim_end_matches('\n'));
    let Some(row) = tx
        .query_opt(
            "SELECT description FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
            &[&task_id],
        )
        .await?
    else {
        return Err(WriteError::NotFound(task_id.to_owned()));
    };
    let current: Option<String> = column(&row, 0)?;
    let current = current.unwrap_or_default();
    if has_heading(&current, heading) {
        return Ok(false);
    }
    let prefix = current.trim_end_matches(is_py_space);
    let next = if prefix.is_empty() {
        section
    } else {
        format!("{prefix}\n\n{section}")
    };
    tx.execute(
        "UPDATE tasks SET description = $2, updated_at = now() WHERE id = $1::text::uuid",
        &[&task_id, &next],
    )
    .await?;
    Ok(true)
}

/// Replace the task's prospective scope (`manual`, `expansion` and `hypothesis`
/// rows) with `files` declared as `manual`, returning the stored paths.
///
/// Paths keep first-seen order with duplicates removed. `observed` rows are
/// kept, and an observed path that is declared again becomes `manual`, as in
/// Python's upsert. An empty list clears the declared rows.
pub async fn replace_declared_files(
    pool: &Pool,
    task_id: &str,
    files: &[String],
) -> Result<Vec<String>, WriteError> {
    pool.transaction(None, async |tx| {
        replace_declared_in(tx, task_id, files).await
    })
    .await
}

pub(crate) async fn replace_declared_in(
    tx: &Transaction<'_>,
    task_id: &str,
    files: &[String],
) -> Result<Vec<String>, WriteError> {
    let mut seen = std::collections::HashSet::new();
    let files: Vec<&String> = files.iter().filter(|path| seen.insert(*path)).collect();
    // The row lock serializes concurrent replacements: without it two batches can
    // both delete, then both insert, and the declared set becomes their union.
    tx.query_opt(
        "SELECT 1 FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
        &[&task_id],
    )
    .await?
    .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
    tx.execute(
        "DELETE FROM task_affected_files WHERE task_id = $1::text::uuid
           AND annotation_source IN ('manual', 'expansion', 'hypothesis')",
        &[&task_id],
    )
    .await?;
    let mut stored = Vec::with_capacity(files.len());
    for path in &files {
        let row = tx
            .query_one(
                "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                 VALUES ($1::text::uuid, $2, 'manual')
                 ON CONFLICT (task_id, file_path) DO UPDATE
                 SET annotation_source = EXCLUDED.annotation_source
                 RETURNING file_path",
                &[&task_id, path],
            )
            .await?;
        stored.push(column(&row, 0)?);
    }
    Ok(stored)
}

/// Python's `set_files`: replace `source`'s rows with `files`, keeping a path another source
/// holds (or a repeat in `files`) as it is and out of the answer.
pub(super) async fn set_source_files_in(
    tx: &Transaction<'_>,
    task_id: &str,
    files: &[String],
    source: &str,
) -> Result<Vec<String>, WriteError> {
    tx.execute(
        "DELETE FROM task_affected_files
         WHERE task_id = $1::text::uuid AND annotation_source = $2",
        &[&task_id, &source],
    )
    .await?;
    let mut stored = Vec::with_capacity(files.len());
    for path in files {
        let row = tx
            .query_opt(
                "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                 VALUES ($1::text::uuid, $2, $3)
                 ON CONFLICT (task_id, file_path) DO NOTHING
                 RETURNING file_path",
                &[&task_id, path, &source],
            )
            .await?;
        if let Some(row) = row {
            stored.push(column(&row, 0)?);
        }
    }
    Ok(stored)
}

async fn require_task(tx: &Transaction<'_>, task_id: &str) -> Result<(), WriteError> {
    tx.query_opt("SELECT 1 FROM tasks WHERE id = $1::text::uuid", &[&task_id])
        .await?
        .map(drop)
        .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))
}

async fn read_artifacts(
    tx: &Transaction<'_>,
    task_id: &str,
    for_update: bool,
) -> Result<Map<String, Value>, WriteError> {
    let sql = if for_update {
        format!("{ARTIFACTS_SELECT} FOR UPDATE")
    } else {
        ARTIFACTS_SELECT.to_owned()
    };
    let row = tx.query_one(&sql, &[&task_id]).await?;
    artifact_payload(&row).map_err(|error| WriteError::Transaction(RowError::from(error).into()))
}

async fn write_artifacts(
    tx: &Transaction<'_>,
    task_id: &str,
    next: &Map<String, Value>,
) -> Result<(), WriteError> {
    let texts: Vec<Option<&str>> = ARTIFACT_TEXT_FIELDS
        .iter()
        .map(|key| next[*key].as_str())
        .collect();
    let ints: Vec<i32> = ARTIFACT_INT_FIELDS
        .iter()
        .map(|key| {
            next[*key]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .unwrap_or(0)
        })
        .collect();
    let converged = next[ARTIFACT_BOOL_FIELD].as_bool().unwrap_or(false);
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&task_id];
    let mut sets = Vec::new();
    for (key, value) in ARTIFACT_TEXT_FIELDS.iter().zip(&texts) {
        params.push(value);
        let cast = if UUID_FIELDS.contains(key) {
            "::text::uuid"
        } else {
            "::text"
        };
        sets.push(format!("{key} = ${}{cast}", params.len()));
    }
    for (key, value) in ARTIFACT_INT_FIELDS.iter().zip(&ints) {
        params.push(value);
        sets.push(format!("{key} = ${}::int4", params.len()));
    }
    params.push(&converged);
    sets.push(format!("{ARTIFACT_BOOL_FIELD} = ${}::bool", params.len()));
    let sql = format!(
        "UPDATE task_artifacts SET {}, updated_at = CURRENT_TIMESTAMP
         WHERE task_id = $1::text::uuid",
        sets.join(", ")
    );
    tx.execute(&sql, &params).await?;
    Ok(())
}

/// Check field names (`_validate_field_names`) and coerce each value to its
/// column's shape: text or null, an integer (null is 0), a boolean (null is false).
fn coerce(fields: &Map<String, Value>) -> Result<Map<String, Value>, WriteError> {
    let known = |key: &str| {
        ARTIFACT_TEXT_FIELDS.contains(&key)
            || ARTIFACT_INT_FIELDS.contains(&key)
            || key == ARTIFACT_BOOL_FIELD
    };
    let mut unknown: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|key| !known(key))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        let mut allowed: Vec<&str> = ARTIFACT_TEXT_FIELDS
            .iter()
            .chain(&ARTIFACT_INT_FIELDS)
            .copied()
            .chain([ARTIFACT_BOOL_FIELD])
            .collect();
        allowed.sort_unstable();
        return Err(WriteError::Invalid(format!(
            "Unknown task artifact field(s): {}. Allowed: {}.",
            unknown.join(", "),
            allowed.join(", ")
        )));
    }
    fields
        .iter()
        .map(|(key, value)| {
            let coerced = if ARTIFACT_INT_FIELDS.contains(&key.as_str()) {
                match value {
                    Value::Null => Value::from(0),
                    Value::Number(n) => n
                        .as_i64()
                        .and_then(|n| i32::try_from(n).ok())
                        .map(Value::from)
                        .ok_or_else(|| invalid_type(key, "an integer"))?,
                    _ => return Err(invalid_type(key, "an integer")),
                }
            } else if key == ARTIFACT_BOOL_FIELD {
                match value {
                    Value::Null => Value::Bool(false),
                    Value::Bool(_) => value.clone(),
                    _ => return Err(invalid_type(key, "a boolean")),
                }
            } else {
                match value {
                    Value::Null | Value::String(_) => value.clone(),
                    _ => return Err(invalid_type(key, "a string or null")),
                }
            };
            Ok((key.clone(), coerced))
        })
        .collect()
}

fn invalid_type(key: &str, expected: &str) -> WriteError {
    WriteError::Invalid(format!("{key} must be {expected}"))
}

fn constraint(predicate: &str, message: &str) -> WriteError {
    WriteError::ArtifactConstraint {
        predicate: predicate.to_owned(),
        message: message.to_owned(),
    }
}

fn is_set(values: &Map<String, Value>, key: &str) -> bool {
    values.get(key).is_some_and(|value| !value.is_null())
}

/// `_validate_constraints` (src/gobby/storage/tasks/_artifacts.py:122-169).
fn validate_constraints(values: &Map<String, Value>) -> Result<(), WriteError> {
    let worktree = is_set(values, "worktree_path");
    let clone = is_set(values, "clone_path");
    let workspace = is_set(values, "integration_workspace_id");
    let integration_clone = is_set(values, "integration_clone_id");
    if worktree != is_set(values, "worktree_id") {
        return Err(constraint(
            "worktree_pair",
            "worktree_path and worktree_id must be set or cleared together",
        ));
    }
    if clone != is_set(values, "clone_id") {
        return Err(constraint(
            "clone_pair",
            "clone_path and clone_id must be set or cleared together",
        ));
    }
    if worktree && clone {
        return Err(constraint(
            "isolation_family_xor",
            "worktree and clone artifact families are mutually exclusive",
        ));
    }
    if is_set(values, "base_commit_sha") && !worktree && !clone {
        return Err(constraint(
            "isolation_base_without_family",
            "base_commit_sha requires an active worktree or clone artifact family",
        ));
    }
    if workspace && integration_clone {
        return Err(constraint(
            "integration_workspace_xor",
            "integration workspace and clone artifacts are mutually exclusive",
        ));
    }
    if (workspace || integration_clone) && !is_set(values, "integration_branch") {
        return Err(constraint(
            "integration_id_without_branch",
            "integration_branch is required when setting an integration workspace id",
        ));
    }
    for field in [
        "plan_enhancement_rounds",
        "plan_enhancement_rounds_completed",
    ] {
        if values
            .get(field)
            .and_then(Value::as_i64)
            .is_some_and(|n| n < 0)
        {
            return Err(WriteError::ArtifactConstraint {
                predicate: format!("{field}_negative"),
                message: format!("{field} must be greater than or equal to 0"),
            });
        }
    }
    Ok(())
}

/// `_enforce_isolation_base` (src/gobby/storage/tasks/_artifacts.py:183-200). The
/// row always exists by now (inserted first, `updated_at` defaults), so only the
/// modifies-isolation arm applies.
fn enforce_isolation_base(
    current: &Map<String, Value>,
    fields: &Map<String, Value>,
    next: &Map<String, Value>,
) -> Result<(), WriteError> {
    let has_path = is_set(next, "worktree_path") || is_set(next, "clone_path");
    if !has_path || is_set(next, "base_commit_sha") {
        return Ok(());
    }
    let modifies = ["worktree_path", "worktree_id", "clone_path", "clone_id"]
        .into_iter()
        .any(|key| {
            fields
                .get(key)
                .is_some_and(|value| current.get(key) != Some(value))
        });
    if modifies {
        return Err(constraint(
            "missing_isolation_base",
            "base_commit_sha is required when setting worktree_path or clone_path",
        ));
    }
    Ok(())
}

/// Python's `re.search(rf"^##\s+{re.escape(heading)}\s*$", text, re.MULTILINE)`:
/// a line starting `##`, whitespace (which may cross lines), the heading, then
/// only whitespace before a line end or the end of the text.
fn has_heading(text: &str, heading: &str) -> bool {
    let mut line_starts =
        std::iter::once(0).chain(text.match_indices('\n').map(|(index, _)| index + 1));
    line_starts.any(|start| {
        let Some(after) = text[start..].strip_prefix("##") else {
            return false;
        };
        let spaced = after.trim_start_matches(is_py_space);
        if spaced.len() == after.len() {
            return false;
        }
        let Some(tail) = spaced.strip_prefix(heading) else {
            return false;
        };
        let run = tail.len() - tail.trim_start_matches(is_py_space).len();
        run == tail.len() || tail[..run].contains('\n')
    })
}

#[cfg(test)]
mod tests {
    use super::has_heading;

    #[test]
    fn heading_match_follows_the_python_pattern() {
        assert!(has_heading("## First\nbody", "First"));
        assert!(has_heading("x\n##   First  \nbody", "First"));
        assert!(has_heading("x\n## First", "First"));
        assert!(!has_heading("## Firstly\n", "First"));
        assert!(!has_heading("##First\n", "First"));
        assert!(!has_heading(" ## First\n", "First"));
        assert!(!has_heading("## First x\n", "First"));
    }
}
