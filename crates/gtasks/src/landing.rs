//! Lands a linked candidate of a task into its main checkout
//! (`src/gobby/tasks/land_commit.py::land_candidate`).
//!
//! Everything from the first read of the tip to the worktree mark runs under Python's landing
//! lock, on the session that holds it. Every write goes through the pool's write fence.

mod git;
mod policy;
mod record;
mod recovery;

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::admission::py_strip;
use gobby_core::config::landing_worktree_limits::CheckoutExpiryOwner;
use gobby_core::daemon_git::DaemonGit;
use gobby_core::family::{ConfigEpoch, FramePublisher};
use gobby_core::json::{Json, PYTHON, dumps};
use gobby_core::mcp::ToolError;
use gobby_core::postgres_pool::{DedicatedSession, FenceCapture, Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Error};
use uuid::Uuid;

use self::git::{Git, GitError, Merged};
use self::record::{RECEIPTS, Receipt, mark_worktree, receipts, record};
use self::recovery::{Landed, recover};
use crate::close::{Admission, CloseRefusal, admit, unevaluated};
use crate::closure::ClosureEvaluator;
use crate::git::require_root;
use crate::landing_freeze::read_freeze;
use crate::lifecycle::{Caller, resolve_lifecycle_task};
use crate::mcp::{notify_parent, raised, write_failure};
use crate::targets::CheckoutRefusal;
use crate::write::claims::{ParentNotice, TaskEscalation, escalate_landing};

/// `advisory_lock`'s pause between tries.
const LOCK_RETRY: Duration = Duration::from_millis(50);
const ATTEMPTS: usize = 3;
/// The one branch whose landings Python bumps managed versions on.
const BUMPED_BRANCH: &str = "0.5.0";

/// What a landing changed in the main checkout.
#[derive(Debug, Clone, Copy)]
pub struct LandedPaths<'a> {
    pub checkout: &'a Path,
    pub project: Uuid,
    pub commit: &'a str,
    pub paths: &'a BTreeSet<String>,
}

/// Re-indexes landed paths. A landing is done before this runs, so a failure is the owner's to
/// log and retry (`_refresh_index`).
pub trait LandedIndex: Send + Sync {
    fn refresh<'a>(&'a self, landed: LandedPaths<'a>) -> BoxFut<'a, ()>;
}

/// The mailbox could not confirm that it stored the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageNotStored;

/// Stores one landing message without waking its recipient
/// (`InterSessionMessageManager.create_message`).
pub trait LandingMessages: Send + Sync {
    fn store<'a>(
        &'a self,
        from: Uuid,
        to: Uuid,
        content: &'a str,
    ) -> BoxFut<'a, Result<(), MessageNotStored>>;
}

/// Local daemon dependencies for the dormant `land_commit` candidate.
pub struct LandCandidateServices {
    pub git: Arc<DaemonGit>,
    pub config: tokio::sync::watch::Receiver<ConfigEpoch>,
    /// Production binding supplies the shared periodic checkout expiry owner.
    pub checkout_expiry_owner: CheckoutExpiryOwner,
    pub machine: Uuid,
    pub evaluator: Arc<dyn ClosureEvaluator>,
    pub index: Arc<dyn LandedIndex>,
    pub messages: Arc<dyn LandingMessages>,
    pub publisher: Option<Arc<dyn FramePublisher>>,
}

/// The verified call: its session and project, and the arguments as given.
pub(crate) struct LandRequest {
    pub session: Uuid,
    pub project: Uuid,
    pub task: String,
    pub commit: String,
}

pub(crate) async fn land_commit(
    pool: &Arc<Pool>,
    services: &Arc<LandCandidateServices>,
    request: LandRequest,
) -> Result<Value, ToolError> {
    let caller = Caller {
        session: request.session,
        project: request.project,
        machine: services.machine,
    };
    // Returned to the pool before Git runs and the lock is waited for.
    let client = pool.get().await.map_err(unavailable)?;
    let task = match resolve_lifecycle_task(&client, &request.task, &caller)
        .await
        .map_err(unavailable)?
    {
        Ok(task) => task.id,
        Err(error) => return Ok(refusal(&error)),
    };
    let sha = py_strip(&request.commit).to_lowercase();
    if !full_sha(&sha) {
        return Ok(refusal("invalid_commit_sha"));
    }
    let Some(stored) = Task::read(&client, task).await.map_err(unavailable)? else {
        return Ok(gone(task));
    };
    let project = stored.project;
    let machine = services.machine.to_string();
    let repo = match require_root(&client, &project.to_string(), &machine)
        .await
        .map_err(unavailable)?
    {
        Ok(root) => PathBuf::from(root),
        Err(error) => {
            let error = error.message(&project.to_string(), &machine);
            return Ok(CheckoutRefusal::Unresolved(error).answer());
        }
    };
    drop(client);

    let git = Git(Arc::clone(&services.git));
    if git.resolve(&repo, &sha).await.as_ref() != Some(&sha) {
        return Ok(refusal("candidate_unresolved"));
    }
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let common = match git.text(&repo, &args).await {
        Ok(common) => PathBuf::from(common),
        Err(error) => return Ok(git_failed(error)),
    };
    let landing = Landing {
        pool: Arc::clone(pool),
        services: Arc::clone(services),
        git,
        caller,
        task,
        project,
        sha,
        repo,
        main: common.parent().unwrap_or(&common).to_owned(),
        common,
    };
    let key = format!("main_checkout_landing:{project}");
    let mut lock = landing_lock(pool, &key).await?;
    // Its own task: a cancelled call must not free the lock while a landing is under way. It
    // carries the request's write fence, so it never lands under a later lease.
    let landed = tokio::spawn(FenceCapture::carry(async move {
        let mut notice = None;
        let answer = landing.run(&mut lock, &mut notice).await;
        // The drop frees the lock too, but only once the server sees the connection close.
        let _ = lock.session_unlock(&key).await;
        drop(lock);
        if let (Some(publisher), Some(notice)) = (&landing.services.publisher, notice) {
            notify_parent(&landing.pool, publisher.as_ref(), task, notice).await;
        }
        answer
    }));
    landed
        .await
        .map_err(|_| raised("The landing did not finish."))?
}

/// The task as the landing lock's holder read it.
struct Task {
    id: Uuid,
    project: Uuid,
    seq: Option<i32>,
    title: String,
    commits: Vec<String>,
    claimant: Option<Uuid>,
    creator: Option<Uuid>,
    delegator: Option<Uuid>,
    updated_at: Option<DateTime<Utc>>,
}

impl Task {
    async fn read(client: &Client, id: Uuid) -> Result<Option<Self>, Error> {
        let row = client
            .query_opt(
                "SELECT project_id, seq_num, title, commits, claimed_by_session_id,
                        created_in_session_id, delegated_by_session_id, updated_at
                 FROM tasks WHERE id = $1",
                &[&id],
            )
            .await?;
        row.map(|row| {
            let commits: Option<Value> = row.try_get(3)?;
            let commits = commits.as_ref().and_then(Value::as_array);
            Ok(Self {
                id,
                project: row.try_get(0)?,
                seq: row.try_get(1)?,
                title: row.try_get(2)?,
                commits: commits
                    .into_iter()
                    .flatten()
                    .filter_map(|commit| commit.as_str().map(str::to_owned))
                    .collect(),
                claimant: row.try_get(4)?,
                creator: row.try_get(5)?,
                delegator: row.try_get(6)?,
                updated_at: row.try_get(7)?,
            })
        })
        .transpose()
    }

    /// The number as Python formats it.
    fn number(&self) -> String {
        self.seq
            .map_or_else(|| "None".to_owned(), |seq| seq.to_string())
    }
}

/// Why a landing stopped: an answer to give, or a failed call.
enum Stop {
    Answer(Value),
    Failed(ToolError),
}

impl From<GitError> for Stop {
    fn from(error: GitError) -> Self {
        Self::Answer(git_failed(error))
    }
}

impl From<ToolError> for Stop {
    fn from(error: ToolError) -> Self {
        Self::Failed(error)
    }
}

/// One attempt's view of the landed branch.
struct Attempt<'a> {
    task: &'a Task,
    branch: &'a str,
    tip: String,
    blockers: Vec<String>,
    /// The admitted decision's revisions, for the receipt.
    admission: Map<String, Value>,
}

/// One landing call.
struct Landing {
    pool: Arc<Pool>,
    services: Arc<LandCandidateServices>,
    git: Git,
    caller: Caller,
    task: Uuid,
    project: Uuid,
    sha: String,
    /// The task project's registered checkout, which may be a linked tree of `main`.
    repo: PathBuf,
    common: PathBuf,
    main: PathBuf,
}

impl Landing {
    async fn run(
        &self,
        lock: &mut DedicatedSession,
        notice: &mut Option<ParentNotice>,
    ) -> Result<Value, ToolError> {
        match self.land(lock, notice).await {
            Ok(answer) | Err(Stop::Answer(answer)) => Ok(answer),
            Err(Stop::Failed(error)) => Err(error),
        }
    }

    async fn land(
        &self,
        lock: &mut DedicatedSession,
        notice: &mut Option<ParentNotice>,
    ) -> Result<Value, Stop> {
        let Some(task) = Task::read(lock.client(), self.task)
            .await
            .map_err(unavailable)?
        else {
            return Ok(gone(self.task));
        };
        let Some(branch) = self.git.branch(&self.main).await? else {
            return Ok(refusal("main_checkout_detached"));
        };
        let mut refusal = Map::new();
        for _ in 0..ATTEMPTS {
            match self.attempt(lock, &task, &branch, notice).await? {
                ControlFlow::Break(answer) => return Ok(answer),
                ControlFlow::Continue(moved) => refusal = moved,
            }
        }
        Ok(refused(refusal, "tip_contention", None))
    }

    /// Lands, refuses, or continues with its refusal terms because the tip moved. Every attempt
    /// re-reads the tip, so a candidate already landed counts.
    async fn attempt(
        &self,
        lock: &mut DedicatedSession,
        task: &Task,
        branch: &str,
        notice: &mut Option<ParentNotice>,
    ) -> Result<ControlFlow<Value, Map<String, Value>>, Stop> {
        let (git, main, sha) = (&self.git, self.main.as_path(), self.sha.as_str());
        let tip = git.tip(main, branch).await?;
        let rows = lock
            .client()
            .query(RECEIPTS, &[&self.task])
            .await
            .map_err(unavailable)?;
        let stored = receipts(&rows).map_err(unavailable)?;
        let scope = self.scope(task, &tip, &stored).await?;
        let (mut blockers, admission) = self
            .judge(lock, task, branch, &tip, scope.as_deref())
            .await?;
        if !self.linked(task).await {
            blockers.push("candidate_not_linked".to_owned());
        }
        let attempt = Attempt {
            task,
            branch,
            tip,
            blockers,
            admission,
        };
        // A freeze governs ref movement only, so a landed candidate still reports landed.
        if git.ancestor(main, sha, &attempt.tip).await? {
            return self
                .replay(lock, attempt, &stored)
                .await
                .map(ControlFlow::Break);
        }
        self.advance(lock, attempt, notice).await
    }

    /// `candidate_scope_paths` over the candidate and every linked commit, or `None` when one
    /// does not resolve.
    async fn scope(
        &self,
        task: &Task,
        tip: &str,
        stored: &[Receipt],
    ) -> Result<Option<Vec<String>>, GitError> {
        let mut scope = BTreeSet::new();
        if task.commits.is_empty() {
            scope = self.commit_scope(tip, &self.sha, stored).await?;
        } else {
            let linked: BTreeSet<&str> = task.commits.iter().map(String::as_str).collect();
            let others = linked.into_iter().filter(|commit| *commit != self.sha);
            for commit in std::iter::once(self.sha.as_str()).chain(others) {
                let Some(commit) = self.git.resolve(&self.main, commit).await else {
                    return Ok(None);
                };
                scope.extend(self.commit_scope(tip, &commit, stored).await?);
            }
        }
        Ok(Some(scope.into_iter().collect()))
    }

    /// One commit's immutable paths. A landed commit keeps the scope it landed with: its
    /// receipt's, or its own first-parent change when no receipt proves one.
    async fn commit_scope(
        &self,
        tip: &str,
        sha: &str,
        stored: &[Receipt],
    ) -> Result<BTreeSet<String>, GitError> {
        let (git, main) = (&self.git, self.main.as_path());
        let base = git.text(main, &["merge-base", tip, sha]).await?;
        if base != sha {
            return git.paths(main, &base, sha).await;
        }
        let receipt = stored.iter().find(|receipt| {
            receipt.commit == sha
                || receipt.facts.get("landed_tip").and_then(Value::as_str) == Some(sha)
        });
        let landed = receipt.and_then(|receipt| {
            let base = receipt.facts.get("integration_base")?.as_str()?;
            full_sha(base).then_some((base, receipt.commit.as_str()))
        });
        let Some((original, commit)) = landed else {
            return git.commit_paths(main, sha).await;
        };
        let base = git.text(main, &["merge-base", original, commit]).await?;
        git.paths(main, &base, commit).await
    }

    /// Captures and judges one coherent snapshot of the task, the caller's definition and the
    /// evidence: the blockers, and the admitted decision's revisions. The evaluation holds no
    /// transaction.
    async fn judge(
        &self,
        lock: &mut DedicatedSession,
        task: &Task,
        branch: &str,
        tip: &str,
        scope: Option<&[String]>,
    ) -> Result<(Vec<String>, Map<String, Value>), Stop> {
        if self.project != self.caller.project {
            let reference = self.task.to_string();
            let admitted = resolve_lifecycle_task(lock.client(), &reference, &self.caller)
                .await
                .map_err(unavailable)?;
            if let Err(error) = admitted {
                return Err(Stop::Answer(refusal(&error)));
            }
        }
        let contains_base = self.git.ancestor(&self.main, tip, &self.sha).await?;
        let paths = scope.unwrap_or_default();
        let mut facts = Map::new();
        for (key, value) in [
            ("closure_intent", json!("landing")),
            ("candidate_commit_sha", json!(self.sha)),
            ("candidate_paths", json!(paths)),
            ("candidate_paths_available", json!(scope.is_some())),
            ("integration_branch", json!(branch)),
            ("integration_base", json!(tip)),
            ("candidate_contains_integration_base", json!(contains_base)),
        ] {
            facts.insert(key.to_owned(), value);
        }
        let admission = Admission {
            task: self.task,
            session: self.caller.session,
            machine: self.caller.machine,
            updated_at: task.updated_at,
            paths,
            facts,
        };
        let prepared = self
            .pool
            .fenced_transaction_on(lock, async |tx| admit(tx, admission).await)
            .await
            .map_err(|error| match error {
                CloseRefusal::Stale(_) => Stop::Answer(refusal("task_changed")),
                CloseRefusal::Transaction(error) => Stop::Failed(unavailable(error)),
                error => Stop::Answer(refusal(&error.to_string())),
            })?;
        let Some(prepared) = prepared else {
            return Ok((vec!["landing_authority_required".to_owned()], Map::new()));
        };
        let decision = self
            .services
            .evaluator
            .evaluate(&prepared.snapshot, &prepared.agent, &prepared.rules)
            .await
            .map_err(|error| {
                let error = unevaluated(&self.task.to_string(), "landing", &error);
                Stop::Answer(refusal(&error.to_string()))
            })?;
        let mut admission = Map::new();
        for (key, value) in [
            ("admission_basis", "request_snapshot".to_owned()),
            ("admission_policy_revision", decision.policy_revision),
            ("admission_snapshot_revision", decision.snapshot_revision),
        ] {
            admission.insert(key.to_owned(), json!(value));
        }
        Ok((decision.blockers, admission))
    }

    async fn linked(&self, task: &Task) -> bool {
        for commit in &task.commits {
            if self.git.resolve(&self.main, commit).await.as_ref() == Some(&self.sha) {
                return true;
            }
        }
        false
    }

    /// Answers for a candidate the tip already holds. Its receipt belongs to the task and the
    /// commit, whoever asks; without one the reflog is read.
    async fn replay(
        &self,
        lock: &mut DedicatedSession,
        attempt: Attempt<'_>,
        stored: &[Receipt],
    ) -> Result<Value, Stop> {
        if let Some(error) = attempt.blockers.first() {
            return Ok(json!({
                "landed": false,
                "error": error,
                "blockers": attempt.blockers,
                "commit_sha": self.sha,
            }));
        }
        let receipt = stored.iter().find(|receipt| receipt.commit == self.sha);
        let (mut answer, usable) = match receipt {
            Some(receipt) => (receipt.answer(true), true),
            None => {
                let landed = Landed {
                    git: &self.git,
                    main: &self.main,
                    common: &self.common,
                    branch: attempt.branch,
                    tip: &attempt.tip,
                };
                let mut recovery = recover(&landed, &self.sha).await;
                recovery.facts.extend(attempt.admission);
                let recorded = record(self, lock, attempt.task, recovery.facts, true).await;
                if recorded.created
                    && let Some((base, tip)) = recovery.index_range
                {
                    match self
                        .git
                        .candidate_paths(&self.main, &base, &self.sha, &tip)
                        .await
                    {
                        Ok(paths) => self.refresh_index(&paths).await,
                        Err(_) => tracing::warn!(
                            target: "gobby.tasks",
                            commit = %self.sha,
                            "Index refresh incomplete after landing"
                        ),
                    }
                }
                (recorded.answer, recorded.lock_usable)
            }
        };
        self.finish(lock, &mut answer, usable).await;
        Ok(Value::Object(answer))
    }

    async fn refresh_index(&self, paths: &BTreeSet<String>) {
        if !paths.is_empty() {
            self.services
                .index
                .refresh(LandedPaths {
                    checkout: &self.main,
                    project: self.project,
                    commit: &self.sha,
                    paths,
                })
                .await;
        }
    }

    async fn finish(
        &self,
        lock: &mut DedicatedSession,
        answer: &mut Map<String, Value>,
        usable: bool,
    ) {
        if usable {
            mark_worktree(self, lock, answer).await;
        } else {
            answer.insert("worktree_merged".to_owned(), json!(false));
        }
    }

    /// Moves the branch to the candidate, or to a merge of it with a tip that moved by other
    /// paths. Nothing here resets the shared checkout to compensate for a failure.
    async fn advance(
        &self,
        lock: &mut DedicatedSession,
        attempt: Attempt<'_>,
        notice: &mut Option<ParentNotice>,
    ) -> Result<ControlFlow<Value, Map<String, Value>>, Stop> {
        let (git, main, sha) = (&self.git, self.main.as_path(), self.sha.as_str());
        let Attempt {
            task,
            branch,
            tip,
            mut blockers,
            admission,
        } = attempt;
        let merged = git.merge_tree(main, &tip, sha).await?;
        let paths = git.candidate_paths(main, &tip, sha, merged.tree()).await?;
        let shared = &paths & &git.paths(main, sha, merged.tree()).await?;
        let missing_carriers = policy::missing_schema_carriers(&paths);
        let class = policy::classify(&paths);
        if !missing_carriers.is_empty() {
            blockers.push("schema_carriers_missing".to_owned());
        }
        if self.frozen(lock.client()).await? {
            blockers.push("landing_frozen".to_owned());
        }
        if !shared.is_empty() {
            blockers.push("base_update_required".to_owned());
        }
        let mut terms = Map::new();
        for (key, value) in [
            ("landed", json!(false)),
            ("commit_sha", json!(sha)),
            ("activation_class", json!(class)),
            ("shared_paths", json!(shared)),
            ("missing_schema_carriers", json!(missing_carriers)),
            ("blockers", json!(blockers)),
        ] {
            terms.insert(key.to_owned(), value);
        }
        if let Some(error) = blockers.first() {
            terms.insert("error".to_owned(), json!(error));
            // Alone, a base update is a conflict the escalation route owns.
            if blockers
                .iter()
                .all(|blocker| blocker == "base_update_required")
            {
                self.escalate(lock, &mut terms, notice).await?;
            }
            return Ok(ControlFlow::Break(Value::Object(terms)));
        }
        if let Some((error, message)) = self.unready(branch).await? {
            return Ok(ControlFlow::Break(refused(terms, error, message)));
        }
        let fast_forward = git.ancestor(main, &tip, sha).await?;
        if !fast_forward && !merged.clean {
            let mut conflict = refusal_terms(terms, "merge_conflict", Some(merged.report));
            self.escalate(lock, &mut conflict, notice).await?;
            return Ok(ControlFlow::Break(Value::Object(conflict)));
        }
        if branch == BUMPED_BRANCH {
            // This landing generates no version bump, so it moves nothing there.
            let error = "binary_version_generation_failed";
            return Ok(ControlFlow::Break(refused(terms, error, None)));
        }
        let (mode, target) = if fast_forward {
            ("ff", sha.to_owned())
        } else {
            ("merge", self.merge(task, &tip, &merged).await?)
        };

        let action = format!(
            "gobby-land candidate={sha} mode={mode} class={class} lander={}",
            self.caller.session
        );
        // The last database step before the ref moves. It narrows the window in which a lost
        // lease can still move the ref; it does not close it.
        self.pool
            .fenced_transaction_on(lock, async |_| Ok::<(), TransactionError>(()))
            .await
            .map_err(unavailable)?;
        let ran = git.fast_forward(main, &target, &action).await;
        // Read whatever Git returned: it can move the ref before it fails.
        let observed = git.tip(main, branch).await?;
        if git.ancestor(main, &target, &observed).await? {
            let mut facts = admission;
            for (key, value) in [
                ("branch", json!(branch)),
                ("integration_base", json!(tip)),
                ("landed_tip", json!(target)),
                ("observed_tip", json!(observed)),
                ("mode", json!(mode)),
                ("activation_class", json!(class)),
                ("provenance", json!("recorded")),
                ("landed_by_session_id", json!(self.caller.session)),
            ] {
                facts.insert(key.to_owned(), value);
            }
            if !fast_forward {
                facts.insert("merge_commit".to_owned(), json!(target));
            }
            let mut recorded = record(self, lock, task, facts, false).await;
            if recorded.created {
                self.refresh_index(&paths).await;
            }
            self.finish(lock, &mut recorded.answer, recorded.lock_usable)
                .await;
            return Ok(ControlFlow::Break(Value::Object(recorded.answer)));
        }
        if observed != tip {
            return Ok(ControlFlow::Continue(terms));
        }
        let (error, message) = if ran.timed_out || ran.code.is_some_and(|code| code < 0) {
            let status = git.run(main, &["status", "--porcelain"]).await;
            ("git_interrupted", status.stdout)
        } else if ran.stderr.contains("would be overwritten") {
            ("checkout_dirty", ran.stderr)
        } else if ran.stderr.contains("index.lock") {
            ("checkout_busy", ran.stderr)
        } else {
            ("git_failed", ran.stderr)
        };
        Ok(ControlFlow::Break(refused(terms, error, Some(message))))
    }

    /// A two-parent merge that neither the ref nor the checkout sees until the fast-forward.
    async fn merge(&self, task: &Task, tip: &str, merged: &Merged) -> Result<String, GitError> {
        let sha = self.sha.as_str();
        let subject = format!("chore: land {} for #{}", &sha[..10], task.number());
        let args = [
            "commit-tree",
            merged.tree(),
            "-p",
            tip,
            "-p",
            sha,
            "-m",
            &subject,
        ];
        self.git.text(&self.main, &args).await
    }

    /// `_landing_frozen`: a freeze refuses everyone but the claim holder of its bound task.
    async fn frozen(&self, client: &Client) -> Result<bool, ToolError> {
        let common = self.common.clone();
        let freeze = tokio::task::spawn_blocking(move || read_freeze(&common))
            .await
            .map_err(|_| raised("The landing freeze was not read."))?;
        Ok(match freeze.task_id {
            _ if !freeze.on => false,
            None => true,
            Some(task) => !holds_claim(client, &task, self.caller.session).await?,
        })
    }

    /// Why the main checkout cannot take the landing now. Landing from the main checkout itself
    /// leaves ordinary changes there for Git to judge.
    async fn unready(
        &self,
        branch: &str,
    ) -> Result<Option<(&'static str, Option<String>)>, GitError> {
        if self.git.branch(&self.main).await?.as_deref() != Some(branch) {
            return Ok(Some(("main_checkout_branch_changed", None)));
        }
        let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
        if resolved(&self.main) == resolved(&self.repo) {
            return Ok(None);
        }
        let status = self.git.run(&self.main, &["status", "--porcelain"]).await;
        Ok(if !status.ok() {
            Some(("git_failed", Some(status.stderr)))
        } else if policy::blocks(&status.stdout, &self.main, &self.repo) {
            Some(("checkout_dirty", Some(status.stdout)))
        } else {
            None
        })
    }

    /// Hands a conflicting landing's task to its escalation route. A closed task has none, so
    /// its refusal stands alone.
    async fn escalate(
        &self,
        lock: &mut DedicatedSession,
        terms: &mut Map<String, Value>,
        notice: &mut Option<ParentNotice>,
    ) -> Result<(), ToolError> {
        let reason = json!({
            "kind": "landing_conflict",
            "commit_sha": terms["commit_sha"],
            "blockers": terms["blockers"],
            "shared_paths": terms["shared_paths"],
        });
        let reason = dumps(&Json::from(&reason), PYTHON).expect("the reason is plain JSON");
        let escalation = TaskEscalation {
            project_id: self.project,
            task_id: self.task,
            caller: self.caller.session,
            reason: &reason,
            current_machine: self.caller.machine,
        };
        *notice = escalate_landing(&self.pool, lock, &escalation)
            .await
            .map_err(write_failure)?;
        if notice.is_some() {
            terms.insert("escalated".to_owned(), json!(true));
        }
        Ok(())
    }
}

/// Waits for the landing lock as Python does, without a limit. No connection is held between
/// tries, so waiting calls cannot use up the pool.
pub(crate) async fn landing_lock(pool: &Pool, key: &str) -> Result<DedicatedSession, ToolError> {
    loop {
        if let Some(lock) = pool
            .try_locked_dedicated_session(key)
            .await
            .map_err(unavailable)?
        {
            return Ok(lock);
        }
        tokio::time::sleep(LOCK_RETRY).await;
    }
}

/// `holds_task_claim`: a stored task that is no UUID, or no longer exists, has no holder.
pub(crate) async fn holds_claim(
    client: &Client,
    task: &str,
    session: Uuid,
) -> Result<bool, ToolError> {
    let Ok(task) = Uuid::parse_str(task) else {
        return Ok(false);
    };
    let held = client
        .query_opt(
            "SELECT 1 FROM tasks WHERE id = $1 AND claimed_by_session_id = $2",
            &[&task, &session],
        )
        .await
        .map_err(unavailable)?;
    Ok(held.is_some())
}

/// A storage failure can name the hub's endpoint, so neither the answer nor the log quotes it.
pub(crate) fn unavailable<E>(_error: E) -> ToolError {
    tracing::warn!(target: "gobby.tasks", "landing storage failed");
    raised("Task storage is temporarily unavailable.")
}

fn full_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn refusal(error: &str) -> Value {
    json!({"landed": false, "error": error})
}

fn gone(task: Uuid) -> Value {
    refusal(&format!("Task {task} not found"))
}

fn git_failed(error: GitError) -> Value {
    json!({"landed": false, "error": "git_failed", "message": error.0})
}

/// `_refused`: the attempt's terms under one blocker.
fn refused(terms: Map<String, Value>, error: &str, message: Option<String>) -> Value {
    Value::Object(refusal_terms(terms, error, message))
}

fn refusal_terms(
    mut terms: Map<String, Value>,
    error: &str,
    message: Option<String>,
) -> Map<String, Value> {
    terms.insert("error".to_owned(), json!(error));
    terms.insert("blockers".to_owned(), json!([error]));
    if let Some(message) = message {
        terms.insert("message".to_owned(), json!(message));
    }
    terms
}
