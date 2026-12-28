//! `create_task` for the calling session (`tasks/_crud.py:65-332`).
//!
//! The session and the task's project resolve first. Then one transaction runs Python's checks in
//! its order (label rule, parent, claim, declared targets, fields, closed parent) and writes the
//! task, its declared files, the `created` link and the dependencies. Python commits each of
//! those writes apart; here a step it lets raise leaves no task (coordinator ruling b7bc9344, a
//! documented difference). Its best-effort steps stay best effort: a failed link is dropped and
//! a refused dependency is answered.
//!
//! `claim=true` in the caller's own project first marks the session active, which commits before
//! that transaction and stays when the create is refused, as in Python. The label rule and the
//! parent are checked before it as well as in the transaction. The claim is part of the
//! transaction, and so is the adoption of the edits the session made before it, which are read
//! first (coordinator ruling 54361844); the claimed-task skill variables are the hook observer's
//! to write (ruling 32194f9f).

use std::collections::BTreeSet;
use std::sync::Arc;

use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::{LockTarget, Pool, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableTransfer;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio_postgres::Client;
use uuid::Uuid;

use super::descriptors::{CREATE_TASK_BRIEF, CREATE_TASK_DESCRIPTION};
use super::update::caller;
use super::write::{CreateTask, confirm_activity, pending_edits_changed, task_error};
use super::{Arguments, pool_failure, raised, scope, tool, write_failure};
use crate::refs::{is_scoped_reference, resolve_mcp_task_reference_with};
use crate::targets::{checkout, declared_targets, missing};
use crate::write::claim_transfer::CheckoutProbe;
use crate::write::claim_transfer::edit_adoption::{Observed, observe};
use crate::write::claims::{AgentTaskClaimMutation, SessionActivity, record_created_claim};
use crate::write::create::{self, Extras, NewTask, TaskSeqAllocation};
use crate::write::dependencies::{self, DependencyType, TaskDependencyMutation};
use crate::write::labels::tool_rule;
use crate::write::{WriteError, task_json};

/// The live configuration key that makes `create_task` answer the whole task.
const SHOW_RESULT_ON_CREATE: &str = "gobby-tasks.show_result_on_create";

pub(super) fn tools(
    pool: &Arc<Pool>,
    current_machine: Uuid,
    config: watch::Receiver<ConfigEpoch>,
    activity: Option<Arc<dyn SessionActivity>>,
    probe: Option<Arc<dyn CheckoutProbe>>,
) -> Vec<ToolDefinition> {
    vec![tool::<CreateTask, _, _>(
        pool,
        "create_task",
        CREATE_TASK_DESCRIPTION,
        CREATE_TASK_BRIEF,
        move |pool, context, arguments| {
            let activity = activity.clone();
            let probe = probe.clone();
            // One read per call, before any await: the call answers from the epoch it started in.
            let show_result = show_result_on_create(&config.borrow());
            create_task(
                pool,
                current_machine,
                show_result,
                activity,
                probe,
                context,
                arguments,
            )
        },
    )]
}

/// `gobby-tasks.show_result_on_create` in `epoch`, else its contract default (false), as
/// Python's `ToolContext.show_result_on_create` (`_context.py:104-107`) reads it.
fn show_result_on_create(epoch: &ConfigEpoch) -> bool {
    epoch
        .active_values
        .get(SHOW_RESULT_ON_CREATE)
        .and_then(Value::as_bool)
        .or_else(|| exact_key_default(SHOW_RESULT_ON_CREATE).and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Why the transaction wrote nothing: the tool's own answer, or a raised failure.
enum Stop {
    Answer(Value),
    Raise(ToolError),
}

impl From<TransactionError> for Stop {
    fn from(error: TransactionError) -> Self {
        WriteError::from(error).into()
    }
}

impl From<WriteError> for Stop {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Invalid(message) => Self::Answer(refused(message)),
            WriteError::ParentClosed {
                ref parent_task_id,
                ref parent_ref,
            } => {
                let mut answer = task_error(error.to_string(), "PARENT_TASK_CLOSED");
                answer["parent_task_id"] = json!(parent_task_id);
                answer["parent_task_ref"] = json!(parent_ref);
                answer["message"] = json!(format!(
                    "Task was not created. {error} Use reopen_task(task_id=\"{parent_ref}\") if \
                     this work belongs under it, or create it under an open parent."
                ));
                Self::Answer(answer)
            }
            WriteError::PendingEditsChanged => Self::Answer(pending_edits_changed()),
            error => Self::Raise(write_failure(error)),
        }
    }
}

/// Python's `{"error": str(exc)}`; the dispatcher appends `"success": false` after it.
fn refused(error: impl std::fmt::Display) -> Value {
    json!({"error": error.to_string()})
}

/// One call, its session and project resolved.
struct Request {
    session: Uuid,
    current_machine: Uuid,
    show_result: bool,
    /// The project to claim the task in, its own, once the session is confirmed active there,
    /// and the edits the session made before it.
    claim: Option<(Uuid, Observed)>,
    /// Why `claim=true` was dropped.
    claim_warning: Option<&'static str>,
    /// `parent_task_id` as given; [`Self::task`] carries none until it resolves.
    parent: Option<String>,
    targets: BTreeSet<String>,
    affected_files: Vec<String>,
    blocks: Vec<String>,
    depends_on: Vec<String>,
    task: NewTask,
    extras: Extras,
}

async fn create_task(
    pool: Arc<Pool>,
    current_machine: Uuid,
    show_result: bool,
    activity: Option<Arc<dyn SessionActivity>>,
    probe: Option<Arc<dyn CheckoutProbe>>,
    context: ToolContext,
    arguments: Arguments<CreateTask>,
) -> Result<Value, ToolError> {
    let Some(session) = caller(&pool, &context, "create_task").await? else {
        return Ok(refused(
            "No session context available. Ensure session_id is set.",
        ));
    };
    let projects = {
        let client = pool.get().await.map_err(pool_failure)?;
        projects(&client, &context, &arguments, session).await?
    };
    let (project_id, own_project) = match projects {
        Ok(projects) => projects,
        Err(error) => return Ok(refused(error)),
    };
    let text = |key: &str| arguments.str(key).map(str::to_owned);
    let texts = |key: &str| {
        arguments
            .strings(key)
            .map(|items| items.into_iter().map(str::to_owned).collect::<Vec<_>>())
    };
    let description = text("description");
    let affected_files = texts("affected_files").unwrap_or_default();
    let mut request = Request {
        session,
        current_machine,
        show_result,
        claim: None,
        claim_warning: None,
        parent: text("parent_task_id").filter(|parent| !parent.is_empty()),
        targets: declared_targets(description.as_deref(), Some(&affected_files)),
        affected_files,
        blocks: texts("blocks").unwrap_or_default(),
        depends_on: texts("depends_on").unwrap_or_default(),
        task: NewTask {
            project_id,
            title: text("title").ok_or_else(|| raised("title is required"))?,
            description,
            parent_task_id: None,
            priority: arguments.int("priority").unwrap_or(2),
            task_type: text("task_type").unwrap_or_else(|| "task".to_owned()),
            labels: texts("labels"),
            category: text("category"),
            validation_criteria: text("validation_criteria"),
            implementation_domain: text("implementation_domain"),
        },
        extras: Extras {
            created_in_session_id: Some(session.to_string()),
            claimed_by_session_id: None,
            additional_skills: texts("additional_skills"),
            start_date: text("start_date"),
            due_date: text("due_date"),
            assigned_agent: None,
        },
    };
    let claim = arguments.bool("claim").unwrap_or(false);
    let created = async {
        if claim && own_project {
            confirm_claim(&pool, activity.as_deref(), probe.as_deref(), &mut request).await?;
        } else if claim {
            request.claim_warning =
                Some("claim=true ignored: cannot claim a task in a different project");
        }
        let claimant = session.to_string();
        let agent_lock = AgentTaskClaimMutation(&claimant);
        let lock = request
            .claim
            .as_ref()
            .map(|_| &agent_lock as &dyn LockTarget);
        pool.transaction_with_savepoints(lock, async |tx| create(tx, &mut request).await)
            .await
    }
    .await;
    match created {
        Ok(answer) | Err(Stop::Answer(answer)) => Ok(answer),
        Err(Stop::Raise(error)) => Err(error),
    }
}

/// Decide the claim in the caller's own project (`_crud.py:158-183`): once the label rule and
/// the parent pass, the session is marked active, or the task is created unclaimed.
async fn confirm_claim(
    pool: &Pool,
    activity: Option<&dyn SessionActivity>,
    probe: Option<&dyn CheckoutProbe>,
    request: &mut Request,
) -> Result<(), Stop> {
    pool.transaction(None, async |tx| admit(tx, request).await)
        .await?;
    let project =
        Uuid::parse_str(&request.task.project_id).map_err(|error| Stop::Raise(raised(error)))?;
    if confirm_activity(activity, request.session, project).await {
        // No ledger names a task that does not exist yet, so every live hold counts.
        let observed = observe(pool, Some(request.session), "", probe).await?;
        request.claim = Some((project, observed));
        request.extras.claimed_by_session_id = Some(request.session.to_string());
    } else {
        request.claim_warning =
            Some("claim=true ignored: current session could not be marked active");
    }
    Ok(())
}

/// The task's project and whether it is the calling session's own (`_crud.py:115-143`): the
/// named project, else the session row's. The inner error is Python's answer.
async fn projects(
    client: &Client,
    context: &ToolContext,
    arguments: &Arguments<CreateTask>,
    session: Uuid,
) -> Result<Result<(String, bool), String>, ToolError> {
    if let Err(error) = scope::session_id(client, context, &session.to_string()).await? {
        return Ok(Err(format!("Cannot resolve session '{session}': {error}")));
    }
    let own: Option<String> = client
        .query_opt(
            "SELECT project_id::text FROM sessions WHERE id = $1",
            &[&session],
        )
        .await
        .map_err(raised)?
        .map(|row| row.try_get::<_, Option<String>>(0))
        .transpose()
        .map_err(raised)?
        .flatten();
    let project = match arguments.str("project").filter(|text| !text.is_empty()) {
        Some(reference) => match scope::project_by_ref(client, reference).await? {
            Some(project) => project,
            None => return Ok(Err(format!("Project not found: {reference}"))),
        },
        None => match &own {
            Some(project) => project.clone(),
            None => {
                return Ok(Err(format!(
                    "Cannot resolve project for session '{session}': Resolved session \
                     '{session}' has no project"
                )));
            }
        },
    };
    let is_own = own.as_deref() == Some(project.as_str());
    Ok(Ok((project, is_own)))
}

/// `resolve_task_id_for_mcp` in `project`, read in `tx` so a reference can name the new task.
async fn resolve(
    tx: &Transaction<'_>,
    reference: &str,
    project: &str,
) -> Result<Result<String, String>, TransactionError> {
    resolve_mcp_task_reference_with(
        tx,
        |tx, statement, params| Box::pin(tx.query(statement, params)),
        reference,
        Some(project),
    )
    .await
}

/// The label rule, then the parent reference, which resolves into the request's task.
async fn admit(tx: &Transaction<'_>, request: &mut Request) -> Result<(), Stop> {
    if let Some(labels) = &request.task.labels
        && let Some(refusal) = tool_rule(tx, Some(request.session), &[], labels).await?
    {
        return Err(Stop::Answer(refused(refusal.message("create_task labels"))));
    }
    if let Some(parent) = &request.parent {
        match resolve(tx, parent, &request.task.project_id).await? {
            Ok(parent) => request.task.parent_task_id = Some(parent),
            Err(error) => {
                return Err(Stop::Answer(refused(format!(
                    "Invalid parent_task_id: {error}"
                ))));
            }
        }
    }
    Ok(())
}

/// Take the locks that `create` shares with other writers, in the order they use: the advisory
/// locks, the existing tasks the create will touch, and a claimant's session variables. The
/// session row comes after them, in `admit` or with the INSERT's foreign keys.
async fn lock(tx: &Transaction<'_>, request: &Request) -> Result<(), Stop> {
    let project = request.task.project_id.as_str();
    tx.acquire_lock(&TaskSeqAllocation(project)).await?;
    if !(request.blocks.is_empty() && request.depends_on.is_empty()) {
        tx.acquire_lock(&TaskDependencyMutation).await?;
    }
    let mut existing = Vec::new();
    for reference in request
        .parent
        .iter()
        .chain(&request.blocks)
        .chain(&request.depends_on)
    {
        // `create` resolves each reference again under the locks and reports one that fails.
        if let Ok(task) = resolve(tx, reference, project).await? {
            existing.push(task);
        }
    }
    create::lock_existing(tx, &existing).await?;
    if request.claim.is_some() {
        tx.acquire_lock(&SessionVariableTransfer::new([request.session]))
            .await?;
    }
    Ok(())
}

async fn create(tx: &mut Transaction<'_>, request: &mut Request) -> Result<Value, Stop> {
    lock(tx, request).await?;
    admit(tx, request).await?;
    let request = &*request;
    let project = request.task.project_id.as_str();
    let session = request.session.to_string();
    let targets_not_found = if request.targets.is_empty() {
        Vec::new()
    } else {
        match checkout(tx, project, Some(&session), request.current_machine).await? {
            Ok(root) => missing(&root, &request.targets),
            Err(refusal) => return Err(Stop::Answer(refusal.answer())),
        }
    };
    let checked = create::checked(&request.task)?;

    let created = create::create_in(tx, &request.task, &checked, &request.extras).await?;
    if !request.affected_files.is_empty() {
        create::declare_files(tx, &created.id, &request.affected_files).await?;
    }
    create::link_creator(tx, &created.id, &session).await?;

    // Python serializes the task it read before the dependencies were written.
    let mut answer = if request.show_result {
        match task_json(tx, &created.id).await? {
            Value::Object(task) => task,
            other => return Err(Stop::Raise(raised(format!("unexpected task: {other}")))),
        }
    } else {
        Map::from_iter([
            ("id".to_owned(), json!(created.id)),
            ("seq_num".to_owned(), json!(created.seq)),
            ("ref".to_owned(), json!(format!("#{}", created.seq))),
        ])
    };
    let dependency_errors = write_dependencies(tx, request, &created.id).await?;

    if let Some((project, observed)) = &request.claim {
        record_created_claim(tx, &created.id, request.session, *project, observed).await?;
    }

    let mut warning = request.claim_warning;
    if let Some(warning) = &warning {
        answer.insert("warning".to_owned(), json!(warning));
    }
    if !targets_not_found.is_empty() {
        answer.insert("targets_not_found".to_owned(), json!(targets_not_found));
    }
    if !dependency_errors.is_empty() {
        let failed = format!(
            "Task created but {} dependency(s) failed",
            dependency_errors.len()
        );
        answer.insert("dependency_errors".to_owned(), json!(dependency_errors));
        // An earlier warning keeps its place; otherwise this one follows the errors.
        let warning = match warning.take() {
            Some(earlier) => format!("{earlier}; {failed}"),
            None => failed,
        };
        answer.insert("warning".to_owned(), json!(warning));
    }
    Ok(Value::Object(answer))
}

/// Write the `blocks` then the `depends_on` edges, answering Python's text for each one refused
/// (`_crud.py:274-309`). Every refusal Python catches is found by a read before its insert, so
/// none leaves the transaction failed and no savepoint is needed.
async fn write_dependencies(
    tx: &Transaction<'_>,
    request: &Request,
    task: &str,
) -> Result<Vec<String>, Stop> {
    let mut errors = Vec::new();
    let edges = request
        .blocks
        .iter()
        .map(|reference| (reference, " (blocks)"))
        .chain(request.depends_on.iter().map(|reference| (reference, "")));
    for (reference, kind) in edges {
        let other = match resolve(tx, reference, &request.task.project_id).await? {
            Ok(other) => other,
            // Python's `TaskNotFoundError` from a project-scoped reference, else a `ValueError`.
            Err(_) if is_scoped_reference(reference) => {
                errors.push(format!("Task '{reference}' not found{kind}"));
                continue;
            }
            Err(error) => {
                errors.push(format!("Invalid ref '{reference}'{kind}: {error}"));
                continue;
            }
        };
        let (dependent, blocker) = if kind.is_empty() {
            (task, other.as_str())
        } else {
            (other.as_str(), task)
        };
        match dependencies::add_in(tx, dependent, blocker, DependencyType::Blocks).await {
            Ok(_) => {}
            Err(error @ WriteError::SelfDependency) => {
                errors.push(format!("Invalid ref '{reference}'{kind}: {error}"));
            }
            Err(WriteError::Cycle { .. }) => {
                errors.push(format!("Cycle detected for '{reference}'{kind}"));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(errors)
}
