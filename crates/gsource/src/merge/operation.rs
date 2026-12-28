//! A durable intent precedes Git. A failed child or settlement leaves the intent
//! visible and blocks automatic adoption of the interrupted checkout.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use gobby_core::git_child::{GitExit, GitOutput};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::repository::{Repository, TIMEOUT, stdout};
use super::{GitVerificationError, mutation_unavailable};

pub(super) struct Owner {
    pub session: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
    pub user: Uuid,
}

#[derive(Debug)]
pub(super) enum Error {
    Git(GitVerificationError),
    Store,
    Refused,
    Denied,
    /// The binding was lost after a command that may have changed the checkout.
    Unsettled,
    Missing,
    Ambiguous(String, Vec<String>),
    Busy,
}

impl From<TransactionError> for Error {
    fn from(error: TransactionError) -> Self {
        if matches!(
            error,
            TransactionError::Stale(_) | TransactionError::Unfenced
        ) {
            return Self::Denied;
        }
        Self::Store
    }
}

impl From<GitVerificationError> for Error {
    fn from(e: GitVerificationError) -> Self {
        Self::Git(e)
    }
}

pub(super) type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(super) fn reply(self, action: &str) -> Value {
        match self {
            Self::Git(GitVerificationError::Metadata(
                gobby_core::project_metadata::MetadataRefusal::PendingRecovery,
            )) => {
                json!({"success": false, "error": "Project metadata recovery is pending", "error_code": "pending_recovery"})
            }
            Self::Denied | Self::Ambiguous(..) => {
                json!({"success": false, "error": "Checkout authority refused", "error_code": "checkout_refused"})
            }
            Self::Unsettled => {
                json!({"success": false, "error": "Checkout authority was lost during the operation. No result was recorded, and the checkout may hold an unfinished merge", "error_code": "merge_unsettled"})
            }
            Self::Missing => {
                json!({"success": false, "error": "Worktree not found or checkout refused", "error_code": "checkout_refused"})
            }
            Self::Busy => {
                json!({"success": false, "error": "Another merge operation is active", "error_code": "merge_in_progress"})
            }
            Self::Store => {
                json!({"success": false, "error": "Merge storage or write authority unavailable", "error_code": "merge_storage_unavailable"})
            }
            Self::Git(GitVerificationError::RefusedSetting(name)) => mutation_unavailable(
                &format!("{action}: the repository's Git setting {name} is not admitted"),
            ),
            Self::Git(GitVerificationError::RefusedLink(path)) => mutation_unavailable(&format!(
                "{action}: the symbolic link {path} differs between the branches"
            )),
            Self::Git(_) | Self::Refused => mutation_unavailable(action),
        }
    }
}

pub(super) struct Checkout<'a> {
    pub pool: &'a Pool,
    pub repo: Repository,
    pub owner: Option<&'a Owner>,
    pub id: Uuid,
    pub project: Uuid,
    /// Set before the first command that may change the checkout.
    changed: AtomicBool,
}

impl<'a> Checkout<'a> {
    pub async fn admit(
        pool: &Pool,
        root: &Path,
        id: Uuid,
        project: Uuid,
        owner: Option<&Owner>,
    ) -> Result<()> {
        if let Some(owner) = owner {
            if project != owner.project
                || !FenceCapture::current_for(pool)
                    .is_some_and(|f| f.is_armed_for(pool) && !f.refused())
            {
                return Err(Error::Denied);
            }
            let path = root.to_str().ok_or(Error::Refused)?;
            let admitted = pool
                .get()
                .await
                .map_err(|_| Error::Store)?
                .query_opt(
                    "SELECT w.id FROM worktrees w JOIN sessions s ON s.id=w.agent_session_id
                 JOIN machines m ON m.id=w.machine_id
                 WHERE w.id=$1 AND w.project_id=$2 AND w.worktree_path=$3
                   AND w.status='active' AND w.branch_name IS NOT NULL
                   AND w.machine_id=$4 AND s.id=$5 AND s.project_id=w.project_id
                   AND s.machine_id=w.machine_id AND s.status='active' AND m.owner_user_id=$6
                   AND NOT EXISTS (SELECT 1 FROM worktrees other WHERE other.id<>w.id
                       AND other.worktree_path=w.worktree_path AND other.status='active')",
                    &[
                        &id,
                        &project,
                        &path,
                        &owner.machine,
                        &owner.session,
                        &owner.user,
                    ],
                )
                .await
                .map_err(|_| Error::Store)?;
            if admitted.is_none() {
                return Err(Error::Denied);
            }
        }
        Ok(())
    }

    pub async fn open(
        pool: &'a Pool,
        root: &Path,
        id: Uuid,
        project: Uuid,
        owner: Option<&'a Owner>,
    ) -> Result<Self> {
        Self::admit(pool, root, id, project, owner).await?;
        // D63 precedes the transaction fence and locked checkout recheck.
        let repo = Repository::acquire(root, TIMEOUT).await?;
        let mut checkout = Self {
            pool,
            repo,
            owner,
            id,
            project,
            changed: AtomicBool::new(false),
        };
        checkout.repo.git_dir = if owner.is_some() {
            checkout
                .transaction(async |tx| {
                    checkout.lock(tx).await?;
                    Ok(checkout.repo.verify().await?)
                })
                .await?
        } else {
            checkout.repo.verify().await?
        };
        Ok(checkout)
    }

    /// Runs `f` in one transaction. A failure after a changing command reads the binding once
    /// more, before the rollback: a loss answers [`Error::Unsettled`], and so does a `Denied` or
    /// `Missing` from `f` itself. Anything else, a failed read included, keeps the original
    /// failure.
    pub async fn transaction<T>(
        &self,
        f: impl AsyncFnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let checked = async |tx: &Transaction<'_>| match f(tx).await {
            Err(error) if self.changed.load(Ordering::Relaxed) => Err(match self.lock(tx).await {
                Err(Error::Unsettled) => Error::Unsettled,
                _ => error,
            }),
            done => done,
        };
        let done = if self.owner.is_some() {
            self.pool.fenced_transaction(None, checked).await
        } else {
            self.pool.transaction(None, checked).await
        };
        // The pool refuses a stale fence itself, outside `f`.
        done.map_err(|error| self.after_change(error))
    }

    fn after_change(&self, error: Error) -> Error {
        match error {
            Error::Denied | Error::Missing if self.changed.load(Ordering::Relaxed) => {
                Error::Unsettled
            }
            error => error,
        }
    }

    /// Reads the caller's binding under the worktree row lock and the shared fence lock, and
    /// returns the bound branch.
    ///
    /// Sessions and machines are read without a lock. Their writers (activation, expiry, wake,
    /// handoff, terminal registration, scheduled maintenance and the Python lifecycle) never
    /// take the worktree row, so a lock here would add an order they do not follow. They can
    /// therefore change the binding while a Git command runs. That command finishes, and this
    /// read refuses what would follow it.
    pub async fn lock(&self, tx: &Transaction<'_>) -> Result<String> {
        self.bound_branch(tx)
            .await
            .map_err(|error| self.after_change(error))
    }

    /// Runs one Git command that changes the checkout, directly after a read of the binding.
    /// Every such command goes through here or through [`Self::replace_conflict`].
    pub async fn change(&self, tx: &Transaction<'_>, args: &[&str]) -> Result<GitOutput> {
        self.lock(tx).await?;
        self.changed.store(true, Ordering::Relaxed);
        Ok(self.repo.run(args).await?)
    }

    pub async fn replace_conflict(
        &self,
        tx: &Transaction<'_>,
        path: &str,
        original: &str,
        contents: &str,
    ) -> Result<()> {
        self.lock(tx).await?;
        self.changed.store(true, Ordering::Relaxed);
        Ok(self.repo.replace_conflict(path, original, contents).await?)
    }

    async fn bound_branch(&self, tx: &Transaction<'_>) -> Result<String> {
        let path = self.repo.root().to_str().ok_or(Error::Refused)?;
        let row = tx
            .query_opt(
                "SELECT branch_name, machine_id, agent_session_id, status FROM worktrees
             WHERE id=$1 AND project_id=$2 AND worktree_path=$3 FOR UPDATE",
                &[&self.id, &self.project, &path],
            )
            .await?
            .ok_or(Error::Missing)?;
        if row.get::<_, Option<String>>("status").as_deref() != Some("active") {
            return Err(Error::Denied);
        }
        if let Some(owner) = self.owner {
            if owner.project != self.project
                || row.get::<_, Uuid>("machine_id") != owner.machine
                || row.get::<_, Option<Uuid>>("agent_session_id") != Some(owner.session)
            {
                return Err(Error::Denied);
            }
            let verified = tx
                .query_opt(
                    "SELECT s.id FROM sessions s JOIN machines m ON m.id=s.machine_id
                 WHERE s.id=$1 AND s.project_id=$2 AND s.machine_id=$3 AND s.status='active'
                   AND m.owner_user_id=$4",
                    &[&owner.session, &owner.project, &owner.machine, &owner.user],
                )
                .await?;
            if verified.is_none() {
                return Err(Error::Denied);
            }
        }
        if tx.query_opt(
            "SELECT id FROM worktrees WHERE id<>$1 AND worktree_path=$2 AND status='active' LIMIT 1",
            &[&self.id, &path],
        ).await?.is_some() {
            return Err(Error::Denied);
        }
        let current = self.repo.current();
        // Read last, and answered first: a lost fence outranks a checkout that cannot be read.
        if self.owner.is_some()
            && !FenceCapture::current_for(self.pool).is_some_and(|f| f.is_current_for(self.pool))
        {
            return Err(Error::Denied);
        }
        current?;
        row.get::<_, Option<String>>("branch_name")
            .ok_or(Error::Refused)
    }

    async fn binding(&self, tx: &Transaction<'_>, op: &Value, phase: &str) -> Result<()> {
        let branch = self.lock(tx).await?;
        let target = string(op, "target")?;
        if op["phase"] != phase
            || op["worktree_id"] != self.id.to_string()
            || op["checkout"] != self.repo.identity()
            || op["branch"] != branch
            || op["project_id"] != self.project.to_string()
            || op["session_id"] != json!(self.owner.map(|o| o.session.to_string()))
            || op["machine_id"] != json!(self.owner.map(|o| o.machine.to_string()))
            || op["user_id"] != json!(self.owner.map(|o| o.user.to_string()))
            || op["attempt_id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_none()
        {
            return Err(Error::Refused);
        }
        self.repo.preflight(target).await?;
        if self.repo.branch().await? != branch
            || self.repo.target(string(op, "target_branch")?).await? != target
        {
            return Err(Error::Refused);
        }
        Ok(())
    }

    pub async fn check(&self, tx: &Transaction<'_>, op: &Value, phase: &str) -> Result<()> {
        self.binding(tx, op, phase).await?;
        let target = string(op, "target")?;
        if self.repo.oid("HEAD").await? != string(op, "head")?
            || self.repo.index().await? != string(op, "index")?
        {
            return Err(Error::Refused);
        }
        if phase == "starting" {
            self.repo.idle().await?;
        } else {
            self.repo
                .merge_identity(string(op, "head")?, target)
                .await?;
            if json!(self.repo.status().await?) != op["status"] {
                return Err(Error::Refused);
            }
            for (path, expected) in op["files"].as_object().ok_or(Error::Refused)? {
                if self.repo.read_file(path).await? != expected.as_str().ok_or(Error::Refused)? {
                    return Err(Error::Refused);
                }
            }
        }
        Ok(())
    }

    pub async fn operation(&self, tx: &Transaction<'_>, id: Uuid) -> Result<Value> {
        let row = tx.query_opt(
            "SELECT git_operation,source_branch,target_branch FROM merge_resolutions WHERE id=$1 AND worktree_id=$2 FOR UPDATE",
            &[&id, &self.id],
        ).await?.ok_or(Error::Missing)?;
        let op = row.get::<_, Option<Value>>(0).ok_or(Error::Refused)?;
        if op["branch"] != row.get::<_, String>(1) || op["target_branch"] != row.get::<_, String>(2)
        {
            return Err(Error::Refused);
        }
        Ok(op)
    }
}

pub(super) fn string<'a>(op: &'a Value, key: &str) -> Result<&'a str> {
    op[key].as_str().ok_or(Error::Refused)
}

#[allow(clippy::too_many_arguments, reason = "one merge start's whole input")]
pub(super) async fn start(
    pool: &Pool,
    root: &Path,
    project: Uuid,
    id: Uuid,
    source: &str,
    target: &str,
    strategy: &str,
    owner: Option<&Owner>,
    resolver: Option<&dyn super::tools::MergeResolver>,
) -> Value {
    let result: Result<Value> = async {
        let checkout = Checkout::open(pool, root, id, project, owner).await?;
        let repo = &checkout.repo;
        let intent = checkout.transaction(async |tx| {
            let branch = checkout.lock(tx).await?;
            if source == target {
                return Ok(Err(json!({"success":false,"error":"source_branch and target_branch must differ. For worktree conflict resolution, source_branch must be the worktree branch and target_branch must be the local branch being merged into."})));
            }
            if source != branch {
                return Ok(Err(json!({"success":false,"error":format!("source_branch '{source}' does not match worktree branch '{branch}'. Use source_branch='{branch}' and target_branch='{target}'.")})));
            }
            if repo.branch().await? != source {
                return Err(Error::Refused);
            }
            if !matches!(strategy, "auto" | "no_ff" | "conflict_only" | "full_file") {
                return Err(Error::Refused);
            }
            let previous = tx.query_opt(
                "SELECT id, status, tier_used, git_operation, source_branch, target_branch
                 FROM merge_resolutions WHERE worktree_id=$1
                 ORDER BY (status='pending' OR coalesce(git_operation->>'phase','complete')<>'complete') DESC,created_at DESC,updated_at DESC,id LIMIT 1 FOR UPDATE",
                &[&id],
            ).await?;
            if let Some(row) = previous {
                let previous_id: Uuid = row.get("id");
                let same = row.get::<_, String>("source_branch") == source
                    && row.get::<_, String>("target_branch") == target;
                let status: String = row.get("status");
                if status == "pending" && !same {
                    let old_source = row.get::<_,String>("source_branch");
                    let old_target = row.get::<_,String>("target_branch");
                    return Ok(Err(json!({"success":false,"error":format!("Active merge resolution already exists for worktree '{id}' with source '{old_source}' and target '{old_target}'"),"resolution_id":previous_id.to_string()})));
                }
                if let Some(op) = row.get::<_, Option<Value>>("git_operation") {
                    if op["phase"] == "active" && same {
                        checkout.check(tx, &op, "active").await?;
                        let rows = tx.query(
                            "SELECT file_path,status FROM merge_conflicts WHERE resolution_id=$1 ORDER BY file_path",
                            &[&previous_id],
                        ).await?;
                        let mut files = Vec::new();
                        let mut resolved_files = Vec::new();
                        for row in rows {
                            let path: String = row.get(0);
                            if row.get::<_, String>(1) == "resolved" {
                                resolved_files.push(path);
                            } else {
                                files.push(json!({"file":path}));
                            }
                        }
                        let mut reply = json!({"success":status=="resolved" && op["files"].as_object().is_some_and(serde_json::Map::is_empty),"resolution_id":previous_id.to_string(),
                            "tier":row.get::<_, Option<String>>("tier_used"),"needs_human_review":!files.is_empty(),
                            "conflicts":files,"resolved_files":resolved_files,"reused_resolution":true});
                        if files.is_empty() && !resolved_files.is_empty() {
                            pending_apply(&mut reply);
                        }
                        return Ok(Err(reply));
                    }
                    if op["phase"] != "complete" {
                        return Err(Error::Busy);
                    }
                    if same && status == "resolved" && strategy != "no_ff" {
                        repo.idle().await?;
                        let head = repo.oid("HEAD").await?;
                        let target_oid = repo.target(target).await?;
                        if op["target"] == target_oid && op["result"] == head {
                            checkout.binding(tx, &op, "complete").await?;
                            if repo.run(&["merge-base","--is-ancestor",&target_oid,&head]).await?.status != GitExit::Code(0) {
                                return Err(Error::Refused);
                            }
                            return Ok(Err(json!({"success":true,"resolution_id":previous_id.to_string(),
                                "tier":row.get::<_, Option<String>>("tier_used"),"needs_human_review":false,
                                "conflicts":[],"resolved_files":[],"reused_resolution":true})));
                        }
                    }
                } else if status == "pending" {
                    let rows = tx.query("SELECT file_path,status FROM merge_conflicts WHERE resolution_id=$1 ORDER BY created_at DESC,id LIMIT 100",&[&previous_id]).await?;
                    if rows.is_empty() {
                        return Err(Error::Busy);
                    }
                    let files = rows.iter().filter(|r|r.get::<_,String>(1)!="resolved").map(|r|json!({"file":r.get::<_,String>(0)})).collect::<Vec<_>>();
                    return Ok(Err(json!({"success":false,"resolution_id":previous_id.to_string(),
                        "tier":row.get::<_, Option<String>>("tier_used"),"needs_human_review":!files.is_empty(),
                        "conflicts":files,"resolved_files":[],"reused_resolution":true})));
                }
            }
            repo.idle().await?;
            let target_oid = repo.target(target).await?;
            repo.preflight(&target_oid).await?;
            let head = repo.oid("HEAD").await?;
            let resolution: Uuid = tx.query_one("SELECT gen_random_uuid()", &[]).await?.get(0);
            let attempt: Uuid = tx.query_one("SELECT gen_random_uuid()", &[]).await?.get(0);
            let op = json!({"phase":"starting","attempt_id":attempt.to_string(),"project_id":project.to_string(),"worktree_id":id.to_string(),
                "checkout":repo.identity(),"branch":source,"target_branch":target,"head":head,"target":target_oid,
                "index":repo.index().await?,"session_id":owner.map(|o|o.session.to_string()),
                "machine_id":owner.map(|o|o.machine.to_string()),"user_id":owner.map(|o|o.user.to_string())});
            tx.execute(
                "INSERT INTO merge_resolutions (id, worktree_id,source_branch,target_branch,status,git_operation)
                 VALUES ($1,$2,$3,$4,'pending',$5)",
                &[&resolution, &id, &source, &target, &op],
            ).await?;
            Ok(Ok((resolution, op)))
        }).await?;
        let (resolution, mut op) = match intent {
            Ok(intent) => intent,
            Err(reply) => return Ok(reply),
        };
        let (mut reply, op) = checkout.transaction(async |tx| {
            checkout.lock(tx).await?;
            if checkout.operation(tx, resolution).await? != op {
                return Err(Error::Refused);
            }
            checkout.check(tx, &op, "starting").await?;
            let target_oid = string(&op, "target")?;
            let message = format!("Merge branch '{target}' into {source}");
            let output = checkout.change(tx, &["merge", "--no-commit", "--no-ff", "--no-edit", "--no-verify", "-m", &message, "--", target_oid]).await?;
            let paths = repo.conflict_paths().await?;
            let success = output.status == GitExit::Code(0) && paths.is_empty();
            if !success && (output.status != GitExit::Code(1) || paths.is_empty()) {
                return Err(Error::Refused);
            }
            let head = string(&op, "head")?;
            let already = success && !repo.marker("MERGE_HEAD").await?;
            if already {
                if repo.run(&["merge-base","--is-ancestor",target_oid,head]).await?.status != GitExit::Code(0) {
                    return Err(Error::Refused);
                }
            } else {
                repo.merge_identity(head,target_oid).await?;
            }
            if repo.oid("HEAD").await? != head || repo.branch().await? != source || repo.target(target).await? != target_oid {
                return Err(Error::Refused);
            }
            let mut files = serde_json::Map::new();
            for path in &paths {
                let text = repo.read_file(path).await?;
                let (ours, theirs) = super::lifecycle::first_hunk(&text).ok_or(Error::Refused)?;
                tx.execute(
                    "INSERT INTO merge_conflicts (id,resolution_id,file_path,ours_content,theirs_content)
                     VALUES (gen_random_uuid(),$1,$2,$3,$4)",
                    &[&resolution, &path, &ours, &theirs],
                ).await?;
                files.insert(path.clone(), json!(text));
            }
            if already {
                op["result"] = json!(head);
            }
            op["phase"] = json!(if already { "complete" } else { "active" });
            op["index"] = json!(repo.index().await?);
            op["status"] = json!(repo.status().await?);
            op["files"] = Value::Object(files);
            let tier = if success { if strategy == "no_ff" { "git_no_ff" } else { "git_auto" } } else { "human_review" };
            let state = if success { "resolved" } else { "pending" };
            let stored_tier = success.then_some(tier);
            checkout.binding(tx, &op, if already {"complete"} else {"active"}).await?;
            checkout.lock(tx).await?;
            tx.execute(
                "UPDATE merge_resolutions SET status=$2,tier_used=$3,git_operation=$4,updated_at=now() WHERE id=$1",
                &[&resolution,&state,&stored_tier,&op],
            ).await?;
            Ok((json!({"success":success,"resolution_id":resolution.to_string(),"tier":tier,"needs_human_review":!success,
                "conflicts":paths.iter().map(|file|json!({"file":file})).collect::<Vec<_>>(),"resolved_files":[]}),
                (!success).then_some(op)))
        }).await?;
        if let (Some(op), Some(model)) = (op, resolver) {
            match super::resolution::suggest_at_start(checkout, resolution, &op, strategy, model).await {
                Ok(Some((tier, paths))) => {
                    reply["tier"] = json!(tier);
                    reply["needs_human_review"] = json!(false);
                    reply["conflicts"] = json!([]);
                    reply["resolved_files"] = json!(paths);
                    pending_apply(&mut reply);
                }
                Ok(None) => {}
                Err(error) => {
                    let mut recovery = error.reply("Could not store merge suggestions");
                    recovery["resolution_id"] = json!(resolution);
                    recovery["next_step"] = json!("merge_status");
                    recovery["message"] = json!("The merge started. Inspect it with merge_status or end it with merge_abort.");
                    return Ok(recovery);
                }
            }
        }
        Ok(reply)
    }.await;
    result.unwrap_or_else(|e| e.reply("Merge start unavailable"))
}

fn pending_apply(reply: &mut Value) {
    reply["next_step"] = json!("merge_apply");
    reply["message"] = json!("Resolutions are stored and pending application. Run merge_apply.");
}

pub(super) async fn for_resolution<'a>(
    pool: &'a Pool,
    root: &Path,
    id: Uuid,
    owner: Option<&'a Owner>,
) -> Result<Checkout<'a>> {
    let row = pool.get().await.map_err(|_| Error::Store)?.query_opt(
        "SELECT w.id,w.project_id FROM merge_resolutions r JOIN worktrees w ON w.id=r.worktree_id WHERE r.id=$1",
        &[&id],
    ).await.map_err(|_| Error::Store)?.ok_or(Error::Missing)?;
    Checkout::open(pool, root, row.get(0), row.get(1), owner).await
}

pub(super) async fn abort(
    pool: &Pool,
    root: &Path,
    resolution: &str,
    owner: Option<&Owner>,
) -> Value {
    let result = async {
        let id = Uuid::parse_str(resolution).map_err(|_| Error::Refused)?;
        let checkout = for_resolution(pool,root,id,owner).await?;
        let op = checkout.transaction(async |tx| {
            checkout.lock(tx).await?;
            let mut op = checkout.operation(tx,id).await?;
            checkout.check(tx,&op,"active").await?;
            let row = tx.query_one("SELECT status FROM merge_resolutions WHERE id=$1", &[&id]).await?;
            if row.get::<_, String>(0) != "pending" {
                return Err(Error::Refused);
            }
            op["phase"] = json!("aborting");
            tx.execute("UPDATE merge_resolutions SET git_operation=$2 WHERE id=$1", &[&id,&op]).await?;
            Ok(op)
        }).await?;
        checkout.transaction(async |tx| {
            checkout.lock(tx).await?;
            if checkout.operation(tx,id).await? != op {
                return Err(Error::Refused);
            }
            checkout.check(tx,&op,"aborting").await?;
            stdout(checkout.change(tx,&["merge","--abort"]).await?)?;
            checkout.repo.idle().await?;
            if checkout.repo.oid("HEAD").await? != string(&op,"head")? ||
                checkout.repo.branch().await? != string(&op,"branch")? {
                return Err(Error::Refused);
            }
            checkout.lock(tx).await?;
            tx.execute("DELETE FROM merge_conflicts WHERE resolution_id=$1", &[&id]).await?;
            tx.execute("DELETE FROM merge_resolutions WHERE id=$1", &[&id]).await?;
            Ok(json!({"success":true,"message":"Merge aborted successfully","resolution_id":resolution}))
        }).await
    }.await;
    result.unwrap_or_else(|e| e.reply("Merge abort unavailable"))
}
