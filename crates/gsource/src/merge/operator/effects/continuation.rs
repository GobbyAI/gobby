use std::collections::BTreeMap;

use super::{
    Error, GitOperation, Transaction, Uuid, Value, delete_resolution, failure, json, resolution,
    verify_active,
};
use gobby_core::git_child::GitExit;

pub(super) enum Finish {
    Done(Value),
    Pending { resolution: Uuid, operation: Value },
}

pub(super) const STAGING: &str = "operator_staging";

fn phase(abort: bool) -> &'static str {
    if abort {
        "operator_aborting"
    } else {
        "operator_applying"
    }
}

fn field<'a>(operation: &'a Value, name: &str) -> Result<&'a str, Error> {
    operation[name].as_str().ok_or(Error::Refused)
}

impl GitOperation<'_> {
    pub(super) async fn snapshot_legacy_merge(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        source: &str,
        target: &str,
        branch: Option<&str>,
        abort: bool,
    ) -> Result<Value, Error> {
        let (head, incoming) = verify_active(self.repo, source, target, branch).await?;
        let branch = branch.ok_or(Error::Refused)?;
        let incoming_branch = if branch == target { source } else { target };
        let worktree = self.checkout.worktree.as_ref().ok_or(Error::Refused)?;
        let paths = if abort {
            self.repo
                .conflict_paths()
                .await
                .map_err(|_| Error::Refused)?
        } else {
            tx.query(
                "SELECT file_path FROM merge_conflicts WHERE resolution_id=$1 FOR UPDATE",
                &[&id],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<Vec<String>, _>>()?
        };
        let mut files = BTreeMap::new();
        for path in paths {
            let content = self
                .repo
                .read_file(&path)
                .await
                .map_err(|_| Error::Refused)?;
            files.insert(path, content);
        }
        let mut snapshot = json!({"phase": "active", "project_id": self.checkout.scope.project,
            "worktree_id": worktree.id, "checkout": self.repo.identity(), "branch": branch,
            "target_branch": incoming_branch, "head": head, "target": incoming,
            "index": self.repo.index().await.map_err(|_| Error::Refused)?,
            "status": self.repo.status().await.map_err(|_| Error::Refused)?, "files": files});
        if !abort && files.is_empty() {
            let predicted = self
                .repo
                .merge_tree(&head, &incoming)
                .await
                .map_err(|_| Error::Refused)?;
            if predicted.status != GitExit::Code(0) {
                return Err(Error::Refused);
            }
            let tree = std::str::from_utf8(&predicted.stdout)
                .map_err(|_| Error::Refused)?
                .split_terminator('\0')
                .next()
                .ok_or(Error::Refused)?;
            snapshot["operator_baseline_tree"] = json!(tree);
        }
        Ok(snapshot)
    }

    pub(super) async fn prepare_continuation(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        mut operation: Value,
        branch: Option<&str>,
        abort: bool,
    ) -> Result<Finish, Error> {
        self.continuation_binding(&operation, branch).await?;
        let current_phase = field(&operation, "phase")?;
        if current_phase == phase(abort) || (!abort && current_phase == STAGING) {
            return Ok(Finish::Pending {
                resolution: id,
                operation,
            });
        }
        if abort && matches!(current_phase, STAGING | "operator_applying") {
            // Only an unfinished apply can switch to abort. A completed Git commit must reconcile as apply.
            self.check_live_merge(&operation)
                .await
                .map_err(|_| Error::Unsettled)?;
            self.check_staging(&operation).await?;
            operation["operator_abort_from_apply"] = json!(true);
            return save_intent(tx, id, operation, phase(true)).await;
        }
        if !matches!(current_phase, "active" | "applying" | "aborting") {
            return Err(Error::Refused);
        }
        // Native intents can be taken over while their original merge snapshot is still present.
        // Completion recovery requires an operator intent with a recorded final tree or abort phase.
        self.check_live_merge(&operation).await?;
        self.check_original_snapshot(&operation).await?;
        let files = operation["files"].as_object().ok_or(Error::Refused)?;
        if !abort {
            let rows = tx.query(
                "SELECT file_path,status,resolved_content FROM merge_conflicts WHERE resolution_id=$1
                 ORDER BY file_path,id FOR UPDATE",
                &[&id],
            ).await?;
            let mut updates = BTreeMap::new();
            let mut unresolved = 0;
            for row in rows {
                let path: String = row.try_get(0)?;
                if row.try_get::<_, &str>(1)? != "resolved" {
                    unresolved += 1;
                    continue;
                }
                let Some(content) = row.try_get::<_, Option<String>>(2)? else {
                    return Ok(Finish::Done(failure(&format!(
                        "Conflict for {path} has no resolved_content; resolve it before applying"
                    ))));
                };
                if !resolution::valid_content(&content) {
                    return Ok(Finish::Done(failure(&format!(
                        "Cannot apply {path}: Resolved content contains Git conflict markers"
                    ))));
                }
                if !files.contains_key(&path) || updates.insert(path, content).is_some() {
                    return Err(Error::Refused);
                }
            }
            if unresolved != 0 {
                return Ok(Finish::Done(
                    json!({"cli_error": format!("Error: {unresolved} unresolved conflict(s). Resolve them before applying.")}),
                ));
            }
            if updates.len() != files.len() {
                return Err(Error::Refused);
            }
            let mut index = BTreeMap::new();
            for path in updates.keys() {
                index.insert(path, self.index_entries(path).await?);
            }
            operation["operator_updates"] = json!(updates);
            self.check_staging(&operation).await?;
            operation["operator_original_index"] = json!(index);
            if let Some(expected) = operation["operator_baseline_tree"].as_str()
                && self.staged_tree(tx).await? != expected
            {
                return Err(Error::Refused);
            }
            // A clean merge may have refreshed the cached index tree.
            operation["index"] = json!(self.repo.index().await.map_err(|_| Error::Refused)?);
        }
        save_intent(tx, id, operation, if abort { phase(true) } else { STAGING }).await
    }

    pub(super) async fn stage_continuation(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        operation: &Value,
    ) -> Result<Finish, Error> {
        self.lock_continuation(tx, id, operation).await?;
        self.check_live_merge(operation).await?;
        let updates = operation["operator_updates"]
            .as_object()
            .ok_or(Error::Refused)?;
        check_updates(tx, id, updates).await?;
        self.check_staging(operation).await?;
        let files = operation["files"].as_object().ok_or(Error::Refused)?;
        for (path, resolved) in updates {
            let content = resolved.as_str().ok_or(Error::Refused)?;
            let original = files
                .get(path)
                .and_then(Value::as_str)
                .ok_or(Error::Refused)?;
            let actual = self
                .repo
                .read_file(path)
                .await
                .map_err(|_| Error::Refused)?;
            if actual != content {
                if actual != original {
                    return Err(Error::Refused);
                }
                self.before_change(tx).await?;
                self.repo
                    .replace_conflict(path, original, content)
                    .await
                    .map_err(|_| Error::Unsettled)?;
            }
            self.change(tx, &["add", "--", path]).await?;
        }
        self.check_staging(operation).await?;
        let mut staged = operation.clone();
        let tree = self.staged_tree(tx).await?;
        if operation["operator_baseline_tree"]
            .as_str()
            .is_some_and(|expected| expected != tree)
        {
            return Err(Error::Refused);
        }
        staged["operator_tree"] = json!(tree);
        staged["index"] = json!(self.repo.index().await.map_err(|_| Error::Unsettled)?);
        save_intent(tx, id, staged, phase(false)).await
    }

    pub(super) async fn complete_continuation(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        operation: &Value,
        abort: bool,
    ) -> Result<Value, Error> {
        self.lock_continuation(tx, id, operation).await?;
        if operation["phase"] != phase(abort) {
            return Err(Error::Refused);
        }
        let head = field(operation, "head")?;
        let incoming = field(operation, "target")?;
        let merging = self
            .repo
            .marker("MERGE_HEAD")
            .await
            .map_err(|_| Error::Refused)?;
        if merging {
            self.check_live_merge(operation).await?;
        }
        if abort {
            if merging {
                if operation["operator_abort_from_apply"] == true {
                    self.check_staging(operation).await?;
                } else {
                    self.check_original_snapshot(operation).await?;
                }
                self.change(tx, &["merge", "--abort"]).await?;
            }
            self.repo.idle().await.map_err(|_| Error::Unsettled)?;
            if self.repo.oid("HEAD").await.map_err(|_| Error::Unsettled)? != head {
                return Err(Error::Unsettled);
            }
            self.repo.current().map_err(|_| Error::Unsettled)?;
            return delete_resolution(tx, id).await;
        }
        let tree = field(operation, "operator_tree")?;
        let files = operation["operator_updates"]
            .as_object()
            .ok_or(Error::Unsettled)?;
        check_updates(tx, id, files).await?;
        if merging {
            if self.staged_tree(tx).await? != tree {
                return Err(Error::Refused);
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
        }
        self.repo
            .no_operation()
            .await
            .map_err(|_| Error::Unsettled)?;
        let commit = self.repo.oid("HEAD").await.map_err(|_| Error::Unsettled)?;
        let parents = self
            .repo
            .text(&["rev-list", "--parents", "-1", &commit])
            .await
            .map_err(|_| Error::Unsettled)?;
        if parents != format!("{commit} {head} {incoming}")
            || self
                .repo
                .oid("HEAD^{tree}")
                .await
                .map_err(|_| Error::Unsettled)?
                != tree
        {
            return Err(Error::Unsettled);
        }
        self.repo.current().map_err(|_| Error::Unsettled)?;
        let mut completed = operation.clone();
        completed["phase"] = json!("complete");
        completed["result"] = json!(commit);
        let row = tx
            .query_one(
                "UPDATE merge_resolutions r SET status='resolved',git_operation=$2,
                   tier_used=COALESCE(NULLIF(tier_used,''),'manual'),updated_at=now()
             WHERE id=$1 RETURNING to_jsonb(r)-'git_operation'",
                &[&id, &completed],
            )
            .await?;
        Ok(json!({"resolution_id": id, "result": {"success": true,
            "resolution": row.try_get::<_, Value>(0)?, "message": "Merge completed successfully",
            "files_merged": files.keys().collect::<Vec<_>>(), "merge_sha": commit, "commit_sha": commit,
            "direct_merge": false}}))
    }

    async fn check_live_merge(&self, operation: &Value) -> Result<(), Error> {
        let head = field(operation, "head")?;
        self.repo
            .merge_identity(head, field(operation, "target")?)
            .await
            .map_err(|_| Error::Refused)?;
        if self.repo.oid("HEAD").await.map_err(|_| Error::Refused)? != head {
            return Err(Error::Refused);
        }
        Ok(())
    }

    async fn check_original_snapshot(&self, operation: &Value) -> Result<(), Error> {
        if self.repo.index().await.map_err(|_| Error::Refused)? != field(operation, "index")?
            || json!(self.repo.status().await.map_err(|_| Error::Refused)?) != operation["status"]
        {
            return Err(Error::Refused);
        }
        for (path, expected) in operation["files"].as_object().ok_or(Error::Refused)? {
            let actual = self
                .repo
                .read_file(path)
                .await
                .map_err(|_| Error::Refused)?;
            if expected.as_str() != Some(actual.as_str()) {
                return Err(Error::Refused);
            }
        }
        Ok(())
    }

    async fn check_staging(&self, operation: &Value) -> Result<(), Error> {
        let updates = operation["operator_updates"]
            .as_object()
            .ok_or(Error::Refused)?;
        let files = operation["files"].as_object().ok_or(Error::Refused)?;
        if !updates.is_empty() {
            let staged = self
                .repo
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
                .any(|path| !updates.contains_key(path))
            {
                return Err(Error::Refused);
            }
        } else if self.repo.index().await.map_err(|_| Error::Refused)? != field(operation, "index")?
        {
            return Err(Error::Refused);
        }
        let unstaged = self
            .repo
            .text(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                "--",
            ])
            .await
            .map_err(|_| Error::Refused)?;
        if unstaged
            .split_terminator('\0')
            .any(|path| !updates.contains_key(path))
        {
            return Err(Error::Refused);
        }
        for (path, resolved) in updates {
            let actual = self
                .repo
                .read_file(path)
                .await
                .map_err(|_| Error::Refused)?;
            if resolved.as_str() != Some(actual.as_str())
                && files.get(path).and_then(Value::as_str) != Some(actual.as_str())
            {
                return Err(Error::Refused);
            }
            self.check_index_contents(operation, path, resolved.as_str() == Some(actual.as_str()))
                .await?;
        }
        Ok(())
    }

    async fn index_entries(&self, path: &str) -> Result<Vec<String>, Error> {
        let output = self
            .repo
            .text(&["ls-files", "--stage", "-z", "--", path])
            .await
            .map_err(|_| Error::Refused)?;
        let entries: Vec<_> = output.split_terminator('\0').map(str::to_owned).collect();
        if entries.is_empty()
            || entries.iter().any(|entry| {
                !entry.split_once('\t').is_some_and(|(_, name)| name == path)
                    || index_mode_and_stage(entry).is_none()
            })
        {
            return Err(Error::Refused);
        }
        Ok(entries)
    }

    async fn check_index_contents(
        &self,
        operation: &Value,
        path: &str,
        resolved_in_worktree: bool,
    ) -> Result<(), Error> {
        let entries = self.index_entries(path).await?;
        let original = operation["operator_original_index"][path].as_array();
        if let Some(original) = original {
            if entries.len() == original.len()
                && entries
                    .iter()
                    .map(String::as_str)
                    .eq(original.iter().filter_map(Value::as_str))
            {
                return Ok(());
            }
        } else if entries
            .iter()
            .all(|entry| index_mode_and_stage(entry).is_some_and(|(_, stage)| stage != "0"))
        {
            return Ok(());
        }
        let [entry] = entries.as_slice() else {
            return Err(Error::Refused);
        };
        let (mode, stage) = index_mode_and_stage(entry).ok_or(Error::Refused)?;
        if !resolved_in_worktree || stage != "0" {
            return Err(Error::Refused);
        }
        if let Some(original) = original {
            let expected_mode = original
                .iter()
                .filter_map(Value::as_str)
                .filter_map(index_mode_and_stage)
                .filter(|(_, stage)| matches!(*stage, "2" | "3"))
                .min_by_key(|(_, stage)| *stage);
            if !expected_mode.is_some_and(|(expected, _)| expected == mode) {
                return Err(Error::Refused);
            }
        }
        let blob = self
            .repo
            .text(&["hash-object", "--no-filters", "--", path])
            .await
            .map_err(|_| Error::Refused)?;
        if *entry != format!("{mode} {blob} 0\t{path}") {
            return Err(Error::Refused);
        }
        Ok(())
    }

    async fn lock_continuation(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        operation: &Value,
    ) -> Result<(), Error> {
        let branch = self.checkout.check(tx, true).await?;
        let row = tx.query_opt(
            "SELECT git_operation FROM merge_resolutions WHERE id=$1 AND status='pending' FOR UPDATE",
            &[&id],
        ).await?.ok_or(Error::Refused)?;
        if row.try_get::<_, Option<Value>>(0)?.as_ref() != Some(operation) {
            return Err(Error::Refused);
        }
        self.continuation_binding(operation, branch.as_deref())
            .await
    }

    async fn staged_tree(&self, tx: &Transaction<'_>) -> Result<String, Error> {
        if !self
            .repo
            .text(&["diff", "--no-ext-diff", "--name-only"])
            .await
            .map_err(|_| Error::Refused)?
            .is_empty()
        {
            return Err(Error::Refused);
        }
        self.before_change(tx).await?;
        self.repo
            .text(&["write-tree"])
            .await
            .map_err(|_| Error::Refused)
    }

    async fn continuation_binding(
        &self,
        operation: &Value,
        branch: Option<&str>,
    ) -> Result<(), Error> {
        let checkout = self.checkout;
        let worktree = checkout.worktree.as_ref().ok_or(Error::Refused)?;
        let source = field(operation, "branch")?;
        let incoming = field(operation, "target")?;
        if operation["worktree_id"] != worktree.id.to_string()
            || operation["project_id"] != checkout.scope.project.to_string()
            || (!operation["machine_id"].is_null()
                && operation["machine_id"] != checkout.scope.machine.to_string())
            || checkout.scope.access.user().is_some_and(|user| {
                !operation["user_id"].is_null() && operation["user_id"] != user.to_string()
            })
            || operation["checkout"] != self.repo.identity()
            || branch != Some(source)
            || self.repo.branch().await.map_err(|_| Error::Refused)? != source
            || self
                .repo
                .target(field(operation, "target_branch")?)
                .await
                .map_err(|_| Error::Refused)?
                != incoming
        {
            return Err(Error::Refused);
        }
        self.repo
            .preflight(incoming)
            .await
            .map_err(|_| Error::Refused)
    }
}

fn index_mode_and_stage(entry: &str) -> Option<(&str, &str)> {
    let (metadata, _) = entry.split_once('\t')?;
    let mut parts = metadata.split(' ');
    let mode = parts.next()?;
    let _ = parts.next()?;
    let stage = parts.next()?;
    (matches!(mode, "100644" | "100755")
        && matches!(stage, "0" | "1" | "2" | "3")
        && parts.next().is_none())
    .then_some((mode, stage))
}

async fn save_intent(
    tx: &Transaction<'_>,
    id: Uuid,
    mut operation: Value,
    phase: &str,
) -> Result<Finish, Error> {
    operation["phase"] = json!(phase);
    tx.execute(
        "UPDATE merge_resolutions SET git_operation=$2 WHERE id=$1",
        &[&id, &operation],
    )
    .await?;
    Ok(Finish::Pending {
        resolution: id,
        operation,
    })
}

async fn check_updates(
    tx: &Transaction<'_>,
    id: Uuid,
    expected: &serde_json::Map<String, Value>,
) -> Result<(), Error> {
    let rows = tx.query(
        "SELECT file_path,status,resolved_content FROM merge_conflicts WHERE resolution_id=$1 FOR UPDATE",
        &[&id],
    ).await?;
    if rows.len() != expected.len() {
        return Err(Error::Refused);
    }
    for row in rows {
        let path: &str = row.try_get(0)?;
        let status: &str = row.try_get(1)?;
        let content: Option<&str> = row.try_get(2)?;
        if status != "resolved"
            || content.is_none()
            || expected.get(path).and_then(Value::as_str) != content
        {
            return Err(Error::Refused);
        }
    }
    Ok(())
}
