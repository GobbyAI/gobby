//! The explicit close entry point shared by preview and finalization.

mod effects;
mod integration;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::daemon_git::DaemonGit;
use gobby_core::family::FramePublisher;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::shell_credit::{COMPLETED_AT, ShellCredit};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) use effects::archive_closed_plans;

use super::envelope_git::Git;
use super::{
    CloseRefusal, CloseRequest, Closed, PreparedClosure, commit_close, prepare_with_git, row_error,
    rules,
};
use crate::closure::ClosureEvaluator;
use crate::detail::{CLOSE_RECEIPTS, close_receipt_rows};
use crate::git::{CheckoutScope, lexical_normal, require_root, resolve_task_repo_path};
use crate::mcp::notify_parent;
use crate::write::claims::ParentNotice;
use integration::{BranchPolicy, Integration};

/// Close input after the front door resolves the task and authenticated caller.
pub struct CloseEnvelope<'a> {
    pub task_id: &'a str,
    pub session_id: Option<&'a str>,
    pub machine_id: &'a str,
    pub reason: &'a str,
    pub commit_sha: Option<&'a str>,
    pub project_path: Option<&'a Path>,
    pub superseded_by: Option<&'a str>,
    pub expected_closure_revision: Option<&'a str>,
}

/// Read foreign-owned dirt in a validated checkout for the supplied task paths.
pub trait ForeignClosePaths: Send + Sync {
    fn foreign_dirty<'a>(
        &'a self,
        owner: &'a str,
        project: &'a str,
        checkout: &'a Path,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Option<BTreeSet<String>>>;
}

/// Capture the candidate's close inputs with the daemon's ownership read seam.
pub async fn prepare_close_envelope_with_ownership(
    pool: &Pool,
    envelope: &CloseEnvelope<'_>,
    ownership: &dyn ForeignClosePaths,
) -> Result<PreparedClosure, CloseRefusal> {
    let observed = hydrate(pool, envelope, Some(ownership), None).await?;
    prepare_with_git(pool, &observed.request, observed.evidence.as_ref()).await
}

/// Capture the effective inputs of a close without mutating the task.
pub async fn prepare_close_envelope(
    pool: &Pool,
    envelope: &CloseEnvelope<'_>,
) -> Result<PreparedClosure, CloseRefusal> {
    let observed = hydrate(pool, envelope, None, None).await?;
    prepare_with_git(pool, &observed.request, observed.evidence.as_ref()).await
}

/// Evaluate and commit an admitted explicit close. The MCP close also archives plans
/// afterwards (`archive_closed_plans`); this entry does not.
pub async fn finalize_close_envelope(
    pool: &Pool,
    envelope: &CloseEnvelope<'_>,
    evaluator: &dyn ClosureEvaluator,
    publisher: Option<&dyn FramePublisher>,
) -> Result<Closed, CloseRefusal> {
    let committed = finalize(pool, envelope, evaluator, publisher, None, "").await?;
    Ok(Closed::of(committed, envelope.task_id))
}

/// Finalize with the same foreign ownership read used by candidate preview.
pub async fn finalize_close_envelope_with_ownership(
    pool: &Pool,
    envelope: &CloseEnvelope<'_>,
    evaluator: &dyn ClosureEvaluator,
    publisher: Option<&dyn FramePublisher>,
    ownership: &dyn ForeignClosePaths,
) -> Result<Closed, CloseRefusal> {
    let committed = finalize(pool, envelope, evaluator, publisher, Some(ownership), "").await?;
    Ok(Closed::of(committed, envelope.task_id))
}

/// The close and its time; `None` when the task was already closed.
pub(crate) async fn finalize(
    pool: &Pool,
    envelope: &CloseEnvelope<'_>,
    evaluator: &dyn ClosureEvaluator,
    publisher: Option<&dyn FramePublisher>,
    ownership: Option<&dyn ForeignClosePaths>,
    changes_summary: &str,
) -> Result<Option<(Closed, String)>, CloseRefusal> {
    let observed = hydrate(pool, envelope, ownership, None).await?;
    let request = &observed.request;
    let closed = commit_close(
        pool,
        request,
        evaluator,
        observed.evidence.as_ref(),
        async || {
            if observed != hydrate(pool, envelope, ownership, observed.evidence.as_ref()).await? {
                return Err(CloseRefusal::Stale(request.task_id.clone()));
            }
            Ok(())
        },
    )
    .await?;
    let Some((closed, stamp)) = closed else {
        return Ok(None);
    };
    if let Some(publisher) = publisher {
        for task in closed
            .closed_ancestors
            .iter()
            .chain(std::iter::once(&closed.task_id))
        {
            publish_close(pool, publisher, task).await;
        }
    }
    if let Some(evidence) = &observed.evidence {
        if let Some(session) = evidence.caller {
            effects::link_closing_session(pool, &closed.task_id, &stamp, session).await;
        }
        if let Some(owner) = evidence.attribution_owner {
            let has_commits = request.facts["commit_shas"]
                .as_array()
                .is_some_and(|commits| !commits.is_empty());
            effects::queue_memory_review(
                pool,
                &closed.task_id,
                &stamp,
                owner,
                changes_summary,
                has_commits,
            )
            .await;
            effects::clear_finished_claim(pool, &closed.task_id, &stamp, owner, has_commits).await;
        }
    }
    Ok(Some((closed, stamp)))
}

async fn publish_close(pool: &Pool, publisher: &dyn FramePublisher, task: &str) {
    let Ok(task_id) = Uuid::parse_str(task) else {
        return;
    };
    let Ok(client) = pool.get().await else { return };
    let Ok(Some(row)) = client
        .query_opt("SELECT seq_num FROM tasks WHERE id = $1", &[&task_id])
        .await
    else {
        return;
    };
    drop(client);
    let Ok(number) = row.try_get::<_, Option<i32>>(0) else {
        return;
    };
    notify_parent(
        pool,
        publisher,
        task_id,
        ParentNotice {
            state: "closed".to_owned(),
            reference: number.map_or_else(|| task.to_owned(), |number| format!("#{number}")),
            event_id: None,
        },
    )
    .await;
}

struct Inputs {
    project: String,
    repo: Option<PathBuf>,
    integration_checkout: Option<PathBuf>,
    task_worktree: Option<PathBuf>,
    linked: Vec<String>,
    variables: Value,
    attribution_owner: Option<Uuid>,
    attribution_checkouts: BTreeMap<String, AttributedCheckout>,
    receipts: Value,
    branch_policy: Option<BranchPolicy>,
    closed: bool,
    revision: Option<String>,
}

async fn inputs(pool: &Pool, envelope: &CloseEnvelope<'_>) -> Result<Inputs, CloseRefusal> {
    let client = pool.get().await.map_err(TransactionError::from)?;
    let task = Uuid::parse_str(envelope.task_id)
        .map_err(|_| CloseRefusal::NotFound(envelope.task_id.into()))?;
    let session = envelope
        .session_id
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| CloseRefusal::SnapshotUnavailable("invalid closing session"))?;
    let row = client
        .query_opt(
            "SELECT t.project_id, t.commits, t.closed_at IS NOT NULL, s.machine_id::text,
                v.variables, s.project_id::text, t.updated_at::text,
                COALESCE(t.claimed_by_session_id, s.id)
         FROM tasks t
         LEFT JOIN sessions s ON s.id = $2
         LEFT JOIN session_variables v ON v.session_id = COALESCE(t.claimed_by_session_id, s.id)
         WHERE t.id = $1",
            &[&task, &session],
        )
        .await
        .map_err(row_error)?
        .ok_or_else(|| CloseRefusal::NotFound(envelope.task_id.into()))?;
    let project_id: Uuid = row.try_get(0).map_err(row_error)?;
    let project = project_id.to_string();
    let closed = row.try_get(2).map_err(row_error)?;
    if closed {
        return Ok(Inputs {
            project,
            repo: None,
            integration_checkout: None,
            task_worktree: None,
            linked: Vec::new(),
            variables: Value::Null,
            attribution_owner: None,
            attribution_checkouts: BTreeMap::new(),
            receipts: Value::Null,
            branch_policy: None,
            closed,
            revision: None,
        });
    }
    let caller_project: Option<String> = row.try_get(5).map_err(row_error)?;
    if caller_project
        .as_ref()
        .is_some_and(|value| value != &project)
    {
        return Err(CloseRefusal::CrossProject);
    }
    let machine: Option<String> = row.try_get(3).map_err(row_error)?;
    if machine
        .as_deref()
        .is_some_and(|value| value != envelope.machine_id)
    {
        return Err(CloseRefusal::RemoteSession);
    }
    let path = envelope
        .project_path
        .map(|path| {
            path.to_str().ok_or_else(|| {
                CloseRefusal::InvalidProjectPath("project_path is not valid UTF-8".to_owned())
            })
        })
        .transpose()?;
    let checkout_scope = CheckoutScope {
        task_id: envelope.task_id,
        project_id: &project,
        current_machine: envelope.machine_id,
        caller_machine: machine.as_deref(),
        project_path: path,
    };
    let repo = match resolve_task_repo_path(&client, &checkout_scope)
        .await
        .map_err(row_error)?
    {
        Ok(repo) => Some(repo),
        Err(error) if path.is_some() || envelope.commit_sha.is_some() => {
            return Err(CloseRefusal::InvalidProjectPath(error.to_string()));
        }
        Err(_) => None,
    };
    let integration_checkout = if path.is_none() {
        repo.clone()
    } else {
        require_root(&client, &project, envelope.machine_id)
            .await
            .map_err(row_error)?
            .ok()
            .map(PathBuf::from)
    };
    let task_worktree = if path.is_none() {
        let artifact: Option<String> = client
            .query_opt(
                "SELECT worktree_path FROM task_artifacts WHERE task_id = $1",
                &[&task],
            )
            .await
            .map_err(row_error)?
            .map(|row| row.try_get(0))
            .transpose()
            .map_err(row_error)?
            .flatten();
        match artifact.as_deref().filter(|path| !path.is_empty()) {
            Some(path) => resolve_task_repo_path(
                &client,
                &CheckoutScope {
                    project_path: Some(path),
                    ..checkout_scope
                },
            )
            .await
            .map_err(row_error)?
            .ok(),
            None => None,
        }
    } else {
        None
    };
    let linked: Option<Value> = row.try_get(1).map_err(row_error)?;
    let linked: Vec<String> = linked
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| CloseRefusal::SnapshotUnavailable("invalid linked commit list"))?
        .unwrap_or_default();
    let variables = row
        .try_get::<_, Option<Value>>(4)
        .map_err(row_error)?
        .unwrap_or_default();
    let mut attribution_checkouts = BTreeMap::new();
    if let Some(checkouts) = variables["task_edited_file_checkouts"][envelope.task_id].as_object() {
        for root in checkouts.keys().filter(|root| !root.is_empty()) {
            let checkout = resolve_task_repo_path(
                &client,
                &CheckoutScope {
                    project_path: Some(root),
                    ..checkout_scope
                },
            )
            .await
            .map_err(row_error)?
            .ok();
            let normalized = checkout.as_deref().unwrap_or_else(|| Path::new(root));
            let normalized = lexical_normal(normalized);
            let canonical = normalized.to_str().unwrap_or(root);
            let row = client
                .query_one(
                    "WITH owners AS (
                    SELECT task_id FROM worktrees WHERE project_id::text = $1
                      AND machine_id::text = $2 AND status <> 'deleting'
                      AND worktree_path IN ($3, $4)
                    UNION ALL
                    SELECT task_id FROM clones WHERE project_id::text = $1
                      AND machine_id::text = $2 AND status <> 'cleanup'
                      AND clone_path IN ($3, $4)
                 )
                 SELECT (SELECT count(*) FROM owners),
                    (SELECT t.id::text FROM owners o JOIN tasks t ON t.id = o.task_id
                     WHERE t.task_type <> 'epic'
                       AND NOT EXISTS (SELECT 1 FROM tasks child WHERE child.parent_task_id = t.id)
                     LIMIT 1),
                    (EXISTS (SELECT 1 FROM worktrees WHERE worktree_path IN ($3, $4)
                       AND (project_id::text = $1 OR machine_id::text <> $2))
                     OR EXISTS (SELECT 1 FROM project_checkouts WHERE project_id::text = $1
                       AND machine_id::text = $2 AND root_path IN ($3, $4)))",
                    &[&project, &envelope.machine_id, &root, &canonical],
                )
                .await
                .map_err(row_error)?;
            let owners: i64 = row.try_get(0).map_err(row_error)?;
            let owner: Option<String> = row.try_get(1).map_err(row_error)?;
            let registered: bool = row.try_get(2).map_err(row_error)?;
            let belongs_to_other_claim = owners == 1
                && owner.as_deref().is_some_and(|owner| {
                    owner != envelope.task_id && variables["claimed_tasks"].get(owner).is_some()
                });
            let has_git = normalized.join(".git").exists();
            let evidence = if belongs_to_other_claim || (!has_git && !registered) {
                AttributedCheckout::Ignore
            } else if let Some(path) = checkout.filter(|_| has_git) {
                AttributedCheckout::Inspect(path)
            } else {
                AttributedCheckout::Unavailable
            };
            attribution_checkouts.insert(root.clone(), evidence);
        }
    }
    let receipts = close_receipt_rows(
        &client
            .query(CLOSE_RECEIPTS, &[&envelope.task_id])
            .await
            .map_err(row_error)?,
    )
    .map_err(row_error)?;
    drop(client);
    let branch_policy = if linked.is_empty() && envelope.commit_sha.is_none() {
        None
    } else {
        Some(
            pool.transaction(None, async |tx| {
                let rows = rules::all(tx, project_id).await?;
                let effective = rules::effective(&rows, &project);
                let policy = rules::installed_project_policy(&effective, &rows);
                Ok::<_, CloseRefusal>(BranchPolicy::of(policy.as_ref()))
            })
            .await?,
        )
    };
    Ok(Inputs {
        project,
        repo,
        integration_checkout,
        task_worktree,
        linked,
        variables,
        attribution_owner: row.try_get(7).map_err(row_error)?,
        attribution_checkouts,
        receipts,
        branch_policy,
        closed,
        revision: row.try_get(6).map_err(row_error)?,
    })
}

async fn hydrate(
    pool: &Pool,
    envelope: &CloseEnvelope<'_>,
    ownership: Option<&dyn ForeignClosePaths>,
    expected: Option<&GitEvidence>,
) -> Result<Observation, CloseRefusal> {
    let input = inputs(pool, envelope).await?;
    if expected.is_some_and(|evidence| evidence.branch_policy != input.branch_policy) {
        return Err(CloseRefusal::Stale(envelope.task_id.to_owned()));
    }
    let mut request = CloseRequest {
        task_id: envelope.task_id.to_owned(),
        session_id: envelope.session_id.map(str::to_owned),
        reason: envelope.reason.to_owned(),
        facts: serde_json::Map::new(),
        prospective_commits: None,
        expected_closure_revision: envelope.expected_closure_revision.map(str::to_owned),
    };
    super::validate(&request)?;
    if input.closed {
        return Ok(Observation {
            request,
            evidence: None,
        });
    }
    let mut unique = HashSet::new();
    let mut linked: Vec<_> = input
        .linked
        .iter()
        .filter(|&sha| unique.insert(sha))
        .cloned()
        .collect();
    let backend = DaemonGit::new();
    let mut repo = input.repo.as_deref().map(|root| Git {
        backend: &backend,
        root,
    });
    if let Some(root) = &input.task_worktree
        && (!linked.is_empty() || envelope.commit_sha.is_some())
    {
        let worktree = Git {
            backend: &backend,
            root,
        };
        let mut reachable = true;
        for revision in linked.iter().map(String::as_str).chain(envelope.commit_sha) {
            let Some(resolved) = worktree.commit(revision).await else {
                reachable = false;
                break;
            };
            if !worktree.ancestor(&resolved, "HEAD").await {
                reachable = false;
                break;
            }
        }
        if reachable {
            repo = Some(worktree);
        }
    }
    let candidate = match (envelope.commit_sha, repo.as_ref()) {
        (Some(revision), Some(repo)) => {
            let full = repo
                .commit(revision)
                .await
                .ok_or(CloseRefusal::InvalidCommit)?;
            extend_linked(repo, &mut linked, &full).await?;
            Some(full)
        }
        (Some(_), None) => return Err(CloseRefusal::InvalidCommit),
        (None, Some(repo)) => match linked.last() {
            Some(last) => repo.commit(last).await,
            None => None,
        },
        (None, None) => None,
    };
    let mut delivered = false;
    let mut resolved = Vec::new();
    let main_root = if let Some(root) = &input.integration_checkout {
        Git {
            backend: &backend,
            root,
        }
        .main_root()
        .await
    } else {
        None
    };
    let main = main_root.as_deref().map(|root| Git {
        backend: &backend,
        root,
    });
    if let Some(repo) = &repo {
        for revision in &linked {
            if let Some(sha) = repo.commit(revision).await {
                resolved.push(sha);
            }
        }
        let complete = resolved.len() == linked.len() && !linked.is_empty();
        if let Some(candidate) = candidate.as_deref() {
            delivered = complete && all_ancestors(repo, &resolved, candidate).await;
        }
    }
    let attribution = inspect_attribution(
        envelope.task_id,
        &input,
        &backend,
        repo.as_ref(),
        &resolved,
        linked.len(),
        ownership,
    )
    .await;
    request.facts = json!({
        "superseded_by": envelope.superseded_by,
        "repository_available": repo.is_some(),
        "commit_shas": linked,
        "candidate_commit_sha": candidate,
        "candidate_covers_linked_commits": delivered,
        "attribution_complete": attribution.complete,
        "task_files_clean": attribution.complete && attribution.dirty.is_empty() && attribution.unavailable.is_empty(),
        "dirty_checkouts": attribution.dirty,
        "unavailable_checkouts": attribution.unavailable,
        "uncredited_calls": attribution.uncredited,
    }).as_object().cloned().expect("literal object");
    let admitted = super::version_receipts::admitted(main.as_ref(), &input.receipts).await;
    let integration = Integration {
        repo: repo.as_ref().map(|git| git.root.to_path_buf()),
        main: main_root,
        linked_count: linked.len(),
        resolved,
        candidate,
    };
    integration
        .observe(
            input.branch_policy.as_ref(),
            &input.receipts,
            &mut request.facts,
        )
        .await?;
    if envelope.commit_sha.is_some() {
        request.prospective_commits = Some(linked);
    }
    Ok(Observation {
        request,
        evidence: Some(GitEvidence {
            enforce_close_scope: ownership.is_some(),
            revision: input.revision,
            caller: envelope
                .session_id
                .and_then(|session| Uuid::parse_str(session).ok()),
            attribution_owner: input.attribution_owner,
            attribution_variables: attribution_state(&input.variables, envelope.task_id),
            attribution_checkouts: input.attribution_checkouts,
            raw_receipts: input.receipts,
            admitted,
            branch_policy: input.branch_policy,
        }),
    })
}

/// `close_task_with_commit`'s proposed links: `full` is appended, or moved to the tip when it
/// descends from every other link.
pub(super) async fn extend_linked(
    repo: &Git<'_>,
    linked: &mut Vec<String>,
    full: &str,
) -> Result<(), CloseRefusal> {
    let same = |sha: &String| full.starts_with(sha.as_str()) || sha.starts_with(full);
    if !linked.iter().any(same) {
        let short = repo
            .text(&["rev-parse", "--short", full])
            .await
            .ok_or(CloseRefusal::InvalidCommit)?;
        linked.push(short);
        return Ok(());
    }
    if linked.last().is_some_and(|last| !same(last)) {
        for other in linked.iter().filter(|sha| !same(sha)) {
            let Some(other) = repo.commit(other).await else {
                return Ok(());
            };
            if !repo.ancestor(&other, full).await {
                return Ok(());
            }
        }
        linked.sort_by_key(same);
    }
    Ok(())
}

async fn all_ancestors(repo: &Git<'_>, linked: &[String], tip: &str) -> bool {
    for sha in linked {
        if !repo.ancestor(sha, tip).await {
            return false;
        }
    }
    true
}

async fn candidate_paths(
    repo: &Git<'_>,
    tip: &str,
    linked: &[String],
    candidate: &str,
    receipts: &Value,
) -> Option<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    for mut sha in linked
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(candidate))
        .collect::<BTreeSet<_>>()
    {
        let mut base = repo.text(&["merge-base", tip, sha]).await?;
        if base == sha {
            let original = receipts
                .as_array()?
                .iter()
                .find(|row| row[1] == sha || row[3]["landed_tip"] == sha)
                .and_then(|row| Some((row[1].as_str()?, row[3]["integration_base"].as_str()?)))
                .filter(|(_, base)| super::envelope_git::full_sha(base));
            if let Some((source, original)) = original {
                if !super::envelope_git::full_sha(source) {
                    return None;
                }
                sha = source;
                base = repo.text(&["merge-base", original, sha]).await?;
            } else {
                let names = repo
                    .run(&[
                        "diff-tree",
                        "--root",
                        "--first-parent",
                        "--diff-merges=first-parent",
                        "-r",
                        "--no-renames",
                        "--name-only",
                        "-z",
                        "--no-commit-id",
                        sha,
                    ])
                    .await?;
                paths.extend(path_set(&names)?);
                continue;
            }
        }
        let names = repo
            .run(&[
                "diff",
                "--no-ext-diff",
                "--no-renames",
                "--name-only",
                "-z",
                &base,
                sha,
            ])
            .await?;
        paths.extend(path_set(&names)?);
    }
    Some(paths)
}

fn path_set(names: &str) -> Option<BTreeSet<String>> {
    names
        .split_terminator('\0')
        .map(|name| {
            (!name.is_empty()
                && Path::new(name)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))))
            .then(|| name.to_owned())
        })
        .collect()
}

#[derive(Default)]
struct Attribution {
    complete: bool,
    dirty: BTreeMap<String, BTreeSet<String>>,
    unavailable: Vec<String>,
    /// The completed shell calls whose files still wait for their credit, by checkout root.
    uncredited: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, PartialEq)]
enum AttributedCheckout {
    Inspect(PathBuf),
    Ignore,
    Unavailable,
}

fn strings(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|path| {
            !path.is_empty()
                && Path::new(path)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
        })
        .map(str::to_owned)
        .collect()
}

/// The stored entries of completed shell calls: checkout root, call id and entry. A call in flight
/// has no completion time.
fn completed_calls(variables: &Value) -> impl Iterator<Item = (&str, &String, &Value)> {
    [
        ("worktree_shell_calls", "root"),
        ("claimed_shell_snapshots", "checkout_root"),
    ]
    .into_iter()
    .flat_map(move |(entries, root)| {
        variables[entries]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, entry)| entry.get(COMPLETED_AT).is_some())
            .map(move |(id, entry)| (entry[root].as_str().unwrap_or_default(), id, entry))
    })
}

fn uncredited_calls(variables: &Value, now: f64) -> BTreeMap<String, BTreeSet<String>> {
    let mut calls = BTreeMap::<_, BTreeSet<_>>::new();
    for (root, id, entry) in completed_calls(variables) {
        if matches!(ShellCredit::of(entry, now), ShellCredit::Owed { .. }) {
            calls.entry(root.to_owned()).or_default().insert(id.clone());
        }
    }
    calls
}

fn attribution_state(variables: &Value, task: &str) -> Value {
    json!([
        completed_calls(variables).collect::<Vec<_>>(),
        variables["task_edited_files"][task],
        variables["task_edited_file_checkouts"][task],
        variables["task_edited_file_checkouts_history"][task],
        variables["claimed_tasks"],
        variables["session_dirty_files"],
        variables["session_dirty_file_checkouts"],
    ])
}

async fn inspect_attribution(
    task: &str,
    input: &Inputs,
    backend: &DaemonGit,
    repo: Option<&Git<'_>>,
    linked: &[String],
    linked_count: usize,
    ownership: Option<&dyn ForeignClosePaths>,
) -> Attribution {
    let variables = &input.variables;
    let raw = strings(&variables["task_edited_files"][task]);
    let live = &variables["task_edited_file_checkouts"][task];
    let history = &variables["task_edited_file_checkouts_history"][task];
    let recorded: BTreeSet<_> = [live, history]
        .into_iter()
        .filter_map(Value::as_object)
        .flat_map(|checkouts| checkouts.values().flat_map(strings))
        .collect();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |now| now.as_secs_f64());
    let uncredited = uncredited_calls(variables, now);
    let mut result = Attribution {
        complete: raw.is_subset(&recorded) && uncredited.is_empty(),
        uncredited,
        ..Attribution::default()
    };
    let mut checkouts: BTreeMap<_, _> = live
        .as_object()
        .into_iter()
        .flatten()
        .map(|(root, paths)| (root.clone(), strings(paths)))
        .filter(|(_, paths)| !paths.is_empty())
        .collect();
    if let Some(repo) = repo
        && raw.is_empty()
        && checkouts.is_empty()
        && linked_count > 0
        && linked.len() == linked_count
    {
        let mut paths = BTreeSet::new();
        for sha in linked {
            let Some(names) = repo
                .run(&[
                    "diff-tree",
                    "--root",
                    "--no-commit-id",
                    "--name-only",
                    "-z",
                    "-r",
                    sha,
                ])
                .await
                .and_then(|names| path_set(&names))
            else {
                return result;
            };
            paths.extend(names);
        }
        checkouts.insert(repo.root.to_string_lossy().into_owned(), paths);
    }
    let owner = input.attribution_owner.map(|id| id.to_string());
    for (root, paths) in checkouts {
        let checkout = match input.attribution_checkouts.get(&root) {
            Some(AttributedCheckout::Inspect(path)) => Some(path.as_path()),
            Some(AttributedCheckout::Ignore) => continue,
            Some(AttributedCheckout::Unavailable) => None,
            None => repo
                .map(|repo| repo.root)
                .filter(|selected| *selected == Path::new(&root)),
        };
        let Some(checkout) = checkout else {
            result.unavailable.push(root);
            continue;
        };
        let checkout = Git {
            backend,
            root: checkout,
        };
        match checkout.dirty_paths(&paths).await {
            Some(mut dirty) => {
                if let Some((ownership, owner)) = ownership.zip(owner.as_deref()) {
                    let eligible = clear_of_owned_dirt(variables, &root, &dirty);
                    if !eligible.is_empty() {
                        match ownership
                            .foreign_dirty(owner, &input.project, checkout.root, &eligible)
                            .await
                        {
                            Some(foreign) => dirty
                                .retain(|path| !eligible.contains(path) || !foreign.contains(path)),
                            None => result.complete = false,
                        }
                    }
                }
                if !dirty.is_empty() {
                    result.dirty.insert(root, dirty);
                }
            }
            None => result.unavailable.push(root),
        }
    }
    result
}

fn clear_of_owned_dirt(
    variables: &Value,
    root: &str,
    dirty: &BTreeSet<String>,
) -> BTreeSet<String> {
    let dirty_checkouts = &variables["session_dirty_file_checkouts"];
    let visible = strings(&dirty_checkouts[root]);
    let recorded: BTreeSet<_> = dirty_checkouts
        .as_object()
        .into_iter()
        .flat_map(|checkouts| checkouts.values().flat_map(strings))
        .collect();
    let mut owned = strings(&variables["session_dirty_files"]);
    owned.retain(|path| visible.contains(path) || !recorded.contains(path));
    dirty
        .iter()
        .filter(|path| {
            !owned
                .iter()
                .any(|owned_path| paths_overlap(path, owned_path))
        })
        .cloned()
        .collect()
}

fn paths_overlap(left: &str, right: &str) -> bool {
    left == "."
        || right == "."
        || Path::new(left).starts_with(right)
        || Path::new(right).starts_with(left)
}

#[derive(PartialEq)]
struct Observation {
    request: CloseRequest,
    evidence: Option<GitEvidence>,
}

#[derive(Clone, PartialEq)]
pub(super) struct GitEvidence {
    pub(super) enforce_close_scope: bool,
    revision: Option<String>,
    caller: Option<Uuid>,
    attribution_owner: Option<Uuid>,
    attribution_variables: Value,
    attribution_checkouts: BTreeMap<String, AttributedCheckout>,
    raw_receipts: Value,
    admitted: Vec<Value>,
    branch_policy: Option<BranchPolicy>,
}

impl GitEvidence {
    pub(super) fn check_branch_policy(
        &self,
        task_id: &str,
        policy: Option<&serde_json::Map<String, Value>>,
    ) -> Result<(), CloseRefusal> {
        if self
            .branch_policy
            .as_ref()
            .is_some_and(|observed| *observed != BranchPolicy::of(policy))
        {
            return Err(CloseRefusal::Stale(task_id.to_owned()));
        }
        Ok(())
    }

    pub(super) async fn check(
        &self,
        tx: &Transaction<'_>,
        task_id: &str,
    ) -> Result<Vec<Value>, CloseRefusal> {
        let row = tx
            .query_one(
                "SELECT t.updated_at::text, COALESCE(t.claimed_by_session_id, s.id), v.variables
                 FROM tasks t
                 LEFT JOIN sessions s ON s.id = $2
                 LEFT JOIN session_variables v ON v.session_id = COALESCE(t.claimed_by_session_id, s.id)
                 WHERE t.id = $1::text::uuid",
                &[&task_id, &self.caller],
            )
            .await?;
        let revision: Option<String> = row.try_get(0).map_err(row_error)?;
        let owner: Option<Uuid> = row.try_get(1).map_err(row_error)?;
        let variables = row
            .try_get::<_, Option<Value>>(2)
            .map_err(row_error)?
            .unwrap_or_default();
        let receipts =
            close_receipt_rows(&tx.query(CLOSE_RECEIPTS, &[&task_id]).await?).map_err(row_error)?;
        if revision != self.revision
            || receipts != self.raw_receipts
            || owner != self.attribution_owner
            || attribution_state(&variables, task_id) != self.attribution_variables
        {
            return Err(CloseRefusal::Stale(task_id.to_owned()));
        }
        Ok(self.admitted.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RED (#27453): a credit that is still owed changes what a close was judged on. A call that
    /// merely runs does not, or no close could finish beside one.
    #[test]
    fn an_owed_file_credit_changes_the_attribution_state() {
        let state = |calls: Value| attribution_state(&json!({"worktree_shell_calls": calls}), "t");
        let running = json!({"root": "/fixture", "started_at": 1.0});
        let mut owed = running.clone();
        owed["completed_at"] = json!(2.0);
        assert_eq!(state(Value::Null), state(json!({"exec-1": running})));
        assert_ne!(state(Value::Null), state(json!({"exec-1": owed})));
    }
}
