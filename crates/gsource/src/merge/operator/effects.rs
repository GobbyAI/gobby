use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_core::git_child::GitExit;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Checkout, Error, no_active};
use crate::merge::{MergeResolver, repository::Repository, resolution};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

impl Checkout {
    pub(super) async fn finish(self, pool: &Arc<Pool>, abort: bool) -> Result<Value, Error> {
        let Some(worktree) = &self.worktree else {
            return Ok(no_active(abort));
        };
        let id = worktree.id;
        let root = worktree.root.clone();
        let pool = Arc::clone(pool);
        let fence = pool.capture_fence();
        if !fence.is_current_for(&pool) {
            return Err(Error::Refused);
        }
        // A disconnected caller cannot cancel a Git update or its restoration.
        tokio::spawn(async move {
            let changed = AtomicBool::new(false);
            let result = fence.clone().scope(pool.fenced_transaction(None, async |tx| {
                let branch = self.check(tx, true).await?;
                let row = tx.query_opt(
                    "SELECT id,source_branch,target_branch,tier_used,git_operation FROM merge_resolutions
                     WHERE worktree_id=$1 AND status='pending' ORDER BY created_at DESC,id LIMIT 1 FOR UPDATE",
                    &[&id],
                ).await?;
                let Some(row) = row else { return Ok(no_active(abort)); };
                let resolution: Uuid = row.try_get(0)?;
                let source: String = row.try_get(1)?;
                let target: String = row.try_get(2)?;
                let tier: Option<String> = row.try_get(3)?;
                let operation: Option<Value> = row.try_get(4)?;
                if operation.is_some() {
                    return Ok(failure("Continue this merge using its owning agent session"));
                }
                let repo = Repository::open(&root, GIT_TIMEOUT).await.map_err(|_| Error::Refused)?;
                let git = GitOperation { checkout: &self, pool: &pool, repo: &repo, changed: &changed };
                let result = if abort {
                    git.abort(tx, resolution, &source, &target, branch.as_deref()).await?
                } else {
                    git.apply(tx, resolution, &source, &target, tier.as_deref(), branch.as_deref()).await?
                };
                repo.current().map_err(|_| Error::Unsettled)?;
                Ok(result)
            })).await;
            if changed.load(Ordering::Relaxed)
                && (result.is_err() || !fence.is_current_for(&pool))
            {
                return Err(Error::Unsettled);
            }
            result
        }).await.map_err(|_| Error::Unsettled)?
    }

    pub(super) async fn resolve_ai(
        self,
        pool: &Arc<Pool>,
        conflict: Value,
        resolver: Option<&dyn MergeResolver>,
    ) -> Result<Value, Error> {
        let Some(model) = resolver else {
            return Ok(
                json!({"conflict_found": true, "provider_unavailable": true, "error": "AI resolution failed"}),
            );
        };
        let checkout = self.worktree.as_ref().ok_or(Error::Refused)?;
        let id = json_id(&conflict, "id")?;
        let resolution_id = json_id(&conflict, "resolution_id")?;
        let path = conflict["file_path"]
            .as_str()
            .ok_or(Error::Refused)?
            .to_owned();
        let fence = pool.capture_fence();
        if !fence.is_current_for(pool) {
            return Err(Error::Refused);
        }
        let repo = Repository::open(&checkout.root, GIT_TIMEOUT)
            .await
            .map_err(|_| Error::Refused)?;
        let worktree_id = checkout.id;
        let (identity, read) = fence
            .clone()
            .scope(pool.fenced_transaction(None, async |tx| {
                let branch = self.check(tx, true).await?;
                let (source, target) =
                    check_conflict(tx, worktree_id, id, resolution_id, &conflict).await?;
                let identity = verify_active(&repo, &source, &target, branch.as_deref()).await?;
                if !repo
                    .conflict_paths()
                    .await
                    .map_err(|_| Error::Refused)?
                    .contains(&path)
                {
                    return Err(Error::Refused);
                }
                let read = repo.read_file(&path).await.map_err(|_| Error::Refused)?;
                Ok((identity, read))
            }))
            .await?;
        let Some(resolved) = resolution::operator_answer(model, &path, &read).await else {
            return Ok(json!({"conflict_found": true, "error": "AI resolution failed"}));
        };
        let pool = Arc::clone(pool);
        tokio::spawn(async move {
            let changed = AtomicBool::new(false);
            let result = fence.clone().scope(pool.fenced_transaction(None, async |tx| {
                let branch = self.check(tx, true).await?;
                let (source, target) = check_conflict(tx, worktree_id, id, resolution_id, &conflict).await?;
                if verify_active(&repo, &source, &target, branch.as_deref()).await? != identity
                    || !repo.conflict_paths().await.map_err(|_| Error::Refused)?.contains(&path)
                {
                    return Err(Error::Refused);
                }
                let git = GitOperation { checkout: &self, pool: &pool, repo: &repo, changed: &changed };
                git.before_change(tx).await?;
                repo.replace_conflict(&path, &read, &resolved).await.map_err(|_| Error::Unsettled)?;
                let row = tx.query_one(
                    "UPDATE merge_conflicts c SET status='resolved',resolved_content=$2,updated_at=now()
                     WHERE id=$1 RETURNING to_jsonb(c)",
                    &[&id, &resolved],
                ).await?;
                Ok(json!({"conflict_found": true, "conflict": row.try_get::<_, Value>(0)?}))
            })).await;
            if changed.load(Ordering::Relaxed)
                && (result.is_err() || !fence.is_current_for(&pool) || repo.current().is_err())
            {
                return Err(Error::Unsettled);
            }
            result
        }).await.map_err(|_| Error::Unsettled)?
    }
}

async fn check_conflict(
    tx: &Transaction<'_>,
    worktree: Uuid,
    id: Uuid,
    resolution: Uuid,
    expected: &Value,
) -> Result<(String, String), Error> {
    let row = tx.query_opt(
        "SELECT to_jsonb(c),r.source_branch,r.target_branch FROM merge_conflicts c JOIN merge_resolutions r ON r.id=c.resolution_id
         WHERE c.id=$1 AND r.id=$2 AND r.worktree_id=$3 AND r.status='pending' AND r.git_operation IS NULL
         FOR UPDATE OF r,c",
        &[&id, &resolution, &worktree],
    ).await?.ok_or(Error::Refused)?;
    if row.try_get::<_, Value>(0)? != *expected {
        return Err(Error::Refused);
    }
    Ok((row.try_get(1)?, row.try_get(2)?))
}

struct GitOperation<'a> {
    checkout: &'a Checkout,
    pool: &'a Pool,
    repo: &'a Repository,
    changed: &'a AtomicBool,
}

impl GitOperation<'_> {
    async fn change(&self, tx: &Transaction<'_>, args: &[&str]) -> Result<(), Error> {
        self.before_change(tx).await?;
        let output = self.repo.run(args).await.map_err(|_| Error::Unsettled)?;
        if output.status != GitExit::Code(0) {
            return Err(Error::Unsettled);
        }
        Ok(())
    }

    async fn before_change(&self, tx: &Transaction<'_>) -> Result<(), Error> {
        self.checkout.check(tx, true).await?;
        if !FenceCapture::current_for(self.pool)
            .is_some_and(|capture| capture.is_current_for(self.pool))
        {
            return Err(Error::Refused);
        }
        self.changed.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn abort(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        source: &str,
        target: &str,
        branch: Option<&str>,
    ) -> Result<Value, Error> {
        let repo = self.repo;
        if repo
            .marker("MERGE_HEAD")
            .await
            .map_err(|_| Error::Refused)?
        {
            verify_active(repo, source, target, branch).await?;
            let head = repo.oid("HEAD").await.map_err(|_| Error::Refused)?;
            self.change(tx, &["merge", "--abort"]).await?;
            if repo.oid("HEAD").await.map_err(|_| Error::Unsettled)? != head {
                return Err(Error::Unsettled);
            }
            repo.no_operation().await.map_err(|_| Error::Unsettled)?;
        }
        tx.execute("DELETE FROM merge_conflicts WHERE resolution_id=$1", &[&id])
            .await?;
        tx.execute("DELETE FROM merge_resolutions WHERE id=$1", &[&id])
            .await?;
        Ok(
            json!({"resolution_id": id, "result": {"success": true, "message": "Merge aborted successfully", "resolution_id": id}}),
        )
    }

    async fn apply(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        source: &str,
        target: &str,
        tier: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Value, Error> {
        let rows = tx.query(
            "SELECT file_path,status,resolved_content FROM merge_conflicts WHERE resolution_id=$1
             ORDER BY file_path,id FOR UPDATE",
            &[&id],
        ).await?;
        let unresolved = rows.iter().try_fold(0, |count, row| {
            row.try_get::<_, &str>(1)
                .map(|status| count + usize::from(status != "resolved"))
        })?;
        if unresolved != 0 {
            return Ok(
                json!({"cli_error": format!("Error: {unresolved} unresolved conflict(s). Resolve them before applying.")}),
            );
        }
        let repo = self.repo;
        let active = repo
            .marker("MERGE_HEAD")
            .await
            .map_err(|_| Error::Refused)?;
        let mut files = Vec::new();
        let (commit, strategy) = if active {
            let (head, incoming) = verify_active(repo, source, target, branch).await?;
            let mut replacements = Vec::new();
            for row in rows {
                let file: String = row.try_get(0)?;
                let Some(content) = row.try_get::<_, Option<String>>(2)? else {
                    return Ok(failure(&format!(
                        "Conflict for {file} has no resolved_content; resolve it before applying"
                    )));
                };
                if !resolution::valid_content(&content) {
                    return Ok(failure(&format!(
                        "Cannot apply {file}: Resolved content contains Git conflict markers"
                    )));
                }
                let before = repo.read_file(&file).await.map_err(|_| Error::Refused)?;
                replacements.push((file, before, content));
            }
            let staged = repo
                .text(&[
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--name-only",
                    "-z",
                    "AUTO_MERGE",
                    "--",
                ])
                .await
                .map_err(|_| Error::Refused)?;
            if staged
                .split_terminator('\0')
                .any(|path| !replacements.iter().any(|(file, _, _)| file == path))
            {
                return Ok(failure(
                    "The active merge contains staged changes outside the recorded conflicts",
                ));
            }
            for (file, before, content) in replacements {
                self.before_change(tx).await?;
                repo.replace_conflict(&file, &before, &content)
                    .await
                    .map_err(|_| Error::Unsettled)?;
                self.change(tx, &["add", "--", &file]).await?;
                files.push(file);
            }
            self.change(
                tx,
                &[
                    "commit",
                    "--no-edit",
                    "--no-verify",
                    "--no-gpg-sign",
                    "--cleanup=verbatim",
                ],
            )
            .await?;
            let commit = repo.oid("HEAD").await.map_err(|_| Error::Unsettled)?;
            let parents = repo
                .text(&["rev-list", "--parents", "-1", &commit])
                .await
                .map_err(|_| Error::Unsettled)?;
            if parents != format!("{commit} {head} {incoming}") {
                return Err(Error::Unsettled);
            }
            (commit, None)
        } else {
            if !rows.is_empty() {
                return Ok(failure(
                    "Cannot apply resolved conflicts: git has no MERGE_HEAD for this resolution",
                ));
            }
            match self.direct(tx, source, target, tier, branch).await? {
                Ok((commit, strategy)) => (commit, Some(strategy)),
                Err(reply) => return Ok(reply),
            }
        };
        let row = tx.query_one(
            "UPDATE merge_resolutions r SET status='resolved',tier_used=COALESCE(NULLIF(tier_used,''),'manual'),updated_at=now()
             WHERE id=$1 RETURNING to_jsonb(r)-'git_operation'",
            &[&id],
        ).await?;
        let mut result = json!({"success": true, "resolution": row.try_get::<_, Value>(0)?,
            "message": "Merge completed successfully", "files_merged": files,
            "merge_sha": commit, "commit_sha": commit, "direct_merge": !active});
        if let Some(strategy) = strategy {
            result["merge_strategy"] = json!(strategy);
        }
        Ok(json!({"resolution_id": id, "result": result}))
    }

    async fn direct(
        &self,
        tx: &Transaction<'_>,
        source: &str,
        target: &str,
        tier: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Result<(String, &'static str), Value>, Error> {
        let repo = self.repo;
        let original = repo.branch().await.map_err(|_| Error::Refused)?;
        if branch != Some(source) || (original != source && original != target) {
            return Ok(Err(failure(
                "Current branch does not match the registered merge checkout",
            )));
        }
        repo.no_operation().await.map_err(|_| Error::Refused)?;
        if !repo.status().await.map_err(|_| Error::Refused)?.is_empty() {
            return Ok(Err(failure("Worktree is dirty before merge")));
        }
        let source_oid = local_branch(repo, source).await?;
        let target_oid = local_branch(repo, target).await?;
        repo.preflight(&source_oid)
            .await
            .map_err(|_| Error::Refused)?;
        repo.preflight(&target_oid)
            .await
            .map_err(|_| Error::Refused)?;
        let no_ff = tier == Some("git_no_ff");
        let already_merged = ancestor(repo, &source_oid, &target_oid).await?;
        if !already_merged && !no_ff && !ancestor(repo, &target_oid, &source_oid).await? {
            return Ok(Err(failure(
                "Direct ff-only merge failed: Not possible to fast-forward, aborting.",
            )));
        }
        if no_ff
            && !already_merged
            && repo
                .merge_tree(&target_oid, &source_oid)
                .await
                .map_err(|_| Error::Refused)?
                .status
                != GitExit::Code(0)
        {
            return Ok(Err(failure(
                "Direct no-ff merge failed: merge would conflict",
            )));
        }
        let strategy = if no_ff { "no-ff" } else { "ff-only" };
        if already_merged {
            return Ok(Ok((target_oid, strategy)));
        }
        if original != target {
            self.change(tx, &["switch", "--no-guess", "--", target])
                .await?;
        }
        let outcome = self
            .run_direct_merge(tx, &source_oid, &target_oid, target, strategy)
            .await;
        if original != target {
            self.change(tx, &["switch", "--no-guess", "--", &original])
                .await?;
            if repo.branch().await.map_err(|_| Error::Unsettled)? != original
                || repo.oid("HEAD").await.map_err(|_| Error::Unsettled)? != source_oid
            {
                return Err(Error::Unsettled);
            }
        }
        Ok(Ok((outcome?, strategy)))
    }

    async fn run_direct_merge(
        &self,
        tx: &Transaction<'_>,
        source: &str,
        target: &str,
        branch: &str,
        strategy: &str,
    ) -> Result<String, Error> {
        let repo = self.repo;
        if repo.oid("HEAD").await.map_err(|_| Error::Unsettled)? != target
            || repo.branch().await.map_err(|_| Error::Unsettled)? != branch
        {
            return Err(Error::Unsettled);
        }
        let flag = if strategy == "no-ff" {
            "--no-ff"
        } else {
            "--ff-only"
        };
        self.change(
            tx,
            &["merge", flag, "--no-edit", "--no-gpg-sign", "--", source],
        )
        .await?;
        let commit = repo.oid("HEAD").await.map_err(|_| Error::Unsettled)?;
        let expected = if strategy == "no-ff" {
            repo.text(&["rev-list", "--parents", "-1", &commit])
                .await
                .map_err(|_| Error::Unsettled)?
                == format!("{commit} {target} {source}")
        } else {
            commit == source
        };
        if local_branch(repo, branch).await? != commit || !expected {
            return Err(Error::Unsettled);
        }
        repo.no_operation().await.map_err(|_| Error::Unsettled)?;
        Ok(commit)
    }
}

async fn verify_active(
    repo: &Repository,
    source: &str,
    target: &str,
    branch: Option<&str>,
) -> Result<(String, String), Error> {
    let current = repo.branch().await.map_err(|_| Error::Refused)?;
    if branch != Some(current.as_str()) || (current != source && current != target) {
        return Err(Error::Refused);
    }
    let head = repo.oid("HEAD").await.map_err(|_| Error::Refused)?;
    let incoming_name = if current == target { source } else { target };
    let incoming = local_branch(repo, incoming_name).await?;
    repo.preflight(&incoming)
        .await
        .map_err(|_| Error::Refused)?;
    repo.merge_identity(&head, &incoming)
        .await
        .map_err(|_| Error::Refused)?;
    Ok((head, incoming))
}

async fn local_branch(repo: &Repository, name: &str) -> Result<String, Error> {
    if name.is_empty() || name.starts_with('-') {
        return Err(Error::Refused);
    }
    let reference = format!("refs/heads/{name}");
    repo.text(&["check-ref-format", &reference])
        .await
        .map_err(|_| Error::Refused)?;
    repo.oid(&format!("{reference}^{{commit}}"))
        .await
        .map_err(|_| Error::Refused)
}

async fn ancestor(repo: &Repository, older: &str, newer: &str) -> Result<bool, Error> {
    match repo
        .run(&["merge-base", "--is-ancestor", older, newer])
        .await
        .map_err(|_| Error::Refused)?
        .status
    {
        GitExit::Code(0) => Ok(true),
        GitExit::Code(1) => Ok(false),
        _ => Err(Error::Refused),
    }
}

fn json_id(value: &Value, key: &str) -> Result<Uuid, Error> {
    value[key]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or(Error::Refused)
}

fn failure(error: &str) -> Value {
    json!({"result": {"success": false, "error": error}})
}
