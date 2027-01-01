//! Local merge transaction and recovery for admitted worktree rows.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::{
    domain_error::DomainError,
    git_child::{GitOutput, with_mutation_locks},
};
use gobby_source::{
    checkout_guard::{Change, ChangeError, CheckoutAuthority, GuardedCheckout},
    merge::GitVerificationError,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    CUTOVER_COMMAND, Names, SCHEMA_IDENTITY_PATH, authority::WorktreeAuthority, succeeded,
};

const MERGE_TIMEOUT: Duration = Duration::from_secs(120);

pub(super) enum Stop {
    Refused(Value),
    Denied(DomainError),
    Unsettled,
}

impl From<GitVerificationError> for Stop {
    fn from(error: GitVerificationError) -> Self {
        Self::Refused(super::failure(guard_error(error)))
    }
}

pub(super) fn guard_error(error: GitVerificationError) -> String {
    match error {
        GitVerificationError::RefusedSetting(setting) => {
            format!("Git configuration or attribute refused: {setting}")
        }
        GitVerificationError::RefusedLink(path) => {
            format!("Merge would change a symbolic link: {path}")
        }
        _ => "Checkout failed Git safety verification".into(),
    }
}

#[derive(Default)]
pub(super) struct Effects {
    changed: bool,
    original_branch: Option<String>,
    stash: Option<String>,
}

impl Effects {
    async fn run(
        &mut self,
        checkout: &GuardedCheckout,
        authority: &impl CheckoutAuthority<Error = DomainError>,
        change: Change<'_>,
    ) -> Result<GitOutput, Stop> {
        self.result(checkout.change(authority, change).await)
    }

    pub(super) async fn run_at(
        &mut self,
        checkout: &GuardedCheckout,
        authority: &impl CheckoutAuthority<Error = DomainError>,
        change: Change<'_>,
        original: &str,
        reflog: Option<&str>,
    ) -> Result<GitOutput, Stop> {
        self.result(
            checkout
                .change_at(authority, change, original, reflog)
                .await,
        )
    }

    fn result(
        &mut self,
        result: Result<GitOutput, ChangeError<DomainError>>,
    ) -> Result<GitOutput, Stop> {
        match result {
            Ok(output) => {
                self.changed = true;
                Ok(output)
            }
            Err(ChangeError::Refused(GitVerificationError::RefusedCheckout)) if self.changed => {
                Err(Stop::Unsettled)
            }
            Err(ChangeError::Refused(error)) => Err(error.into()),
            Err(ChangeError::Denied(error)) if !self.changed => Err(Stop::Denied(error)),
            Err(ChangeError::Denied(_) | ChangeError::Unsettled) => Err(Stop::Unsettled),
        }
    }

    pub(super) async fn stash_named(
        &mut self,
        target: &GuardedCheckout,
        authority: &impl CheckoutAuthority<Error = DomainError>,
        marker: &str,
    ) -> Result<(), Stop> {
        let result = self
            .run(target, authority, Change::StashGobby(marker))
            .await;
        if result.is_err() {
            target.reserve_recovery();
        }
        self.stash = target
            .stash_by_marker(marker)
            .await
            .map_err(|_| Stop::Unsettled)?;
        if let Some(oid) = &self.stash {
            tracing::info!(
                stash_sha = oid.as_str(),
                "worktree merge recovery stash created"
            );
        }
        if succeeded(&result?) {
            Ok(())
        } else {
            Err(Stop::Unsettled)
        }
    }

    pub(super) fn stash_oid(&self) -> Option<&str> {
        self.stash.as_deref()
    }

    async fn restore(
        &mut self,
        target: &GuardedCheckout,
        authority: &WorktreeAuthority<'_>,
    ) -> Result<(), Stop> {
        if self.stash.is_some() || self.original_branch.is_some() {
            target.reserve_recovery();
        }
        if let Some(oid) = self.stash.clone() {
            let output = self
                .run(target, authority, Change::ApplyStash(&oid))
                .await
                .map_err(|_| Stop::Unsettled)?;
            if !succeeded(&output) {
                return Err(Stop::Unsettled);
            }
        }
        if let Some(original) = self.original_branch.take() {
            let output = self
                .run(target, authority, Change::Switch(&original))
                .await
                .map_err(|_| Stop::Unsettled)?;
            if !succeeded(&output) {
                return Err(Stop::Unsettled);
            }
        }
        Ok(())
    }
}

fn is_gobby(path: &str) -> bool {
    path == ".gobby" || path.starts_with(".gobby/")
}

fn overlaps(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b)
            .is_some_and(|suffix| suffix.starts_with('/'))
        || b.strip_prefix(a)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn status_paths(records: &[String]) -> Result<Vec<(&str, &str)>, Stop> {
    let mut entries = Vec::new();
    let mut records = records.iter();
    while let Some(record) = records.next() {
        let path = record
            .get(3..)
            .ok_or(GitVerificationError::RefusedCheckout)?;
        let status = record
            .get(..2)
            .ok_or(GitVerificationError::RefusedCheckout)?;
        entries.push((path, record.as_str()));
        if status.contains(['R', 'C']) {
            let original = records
                .next()
                .ok_or(GitVerificationError::RefusedCheckout)?;
            entries.push((original, record));
        }
    }
    Ok(entries)
}

fn answer(names: &Names, target_worktree: Option<&str>, mut details: Value) -> Value {
    details["worktree_path"] = json!(names.worktree);
    details["project_path"] = json!(names.project_path());
    details["target_worktree_path"] = json!(target_worktree);
    details["source_branch"] = json!(names.source);
    details["target_branch"] = json!(names.target);
    details
}

fn unsettled(names: &Names, target_worktree: Option<&str>, effects: &Effects) -> Value {
    let details = json!({
        "success": false,
        "error_code": "merge_unsettled",
        "error": "Merge outcome is unsettled",
        "pushed": false,
    });
    answer(names, target_worktree, with_stash(details, effects))
}

fn with_stash(mut details: Value, effects: &Effects) -> Value {
    if let Some(oid) = &effects.stash {
        details["stash_sha"] = json!(oid);
        details["stash_notice"] = json!(
            "The recovery stash was kept. Match its SHA in git stash list --format='%gd %H %gs' and drop that entry when it is safe to remove."
        );
    }
    details
}

struct Repositories<'a> {
    project: &'a GuardedCheckout,
    target: &'a GuardedCheckout,
    target_worktree: Option<&'a str>,
}

async fn open_repositories(
    root: &Path,
    target_path: &Path,
) -> Result<(GuardedCheckout, Option<GuardedCheckout>), GitVerificationError> {
    let project = GuardedCheckout::open_landing(root, MERGE_TIMEOUT).await?;
    if target_path == root {
        return Ok((project, None));
    }
    let target = GuardedCheckout::open_landing(target_path, MERGE_TIMEOUT).await?;
    if !project.owns_repository_of(&target) {
        return Err(GitVerificationError::RefusedCheckout);
    }
    Ok((project, Some(target)))
}

pub(super) async fn land(
    home: &Path,
    names: &Names,
    target_worktree: Option<String>,
    authority: &WorktreeAuthority<'_>,
    task: Option<Uuid>,
) -> Result<Value, DomainError> {
    let target_name = target_worktree.as_deref();
    let target_path = target_name.map_or(names.repo.as_path(), Path::new);
    let mut effects = Effects::default();
    let (project, linked_target) = match open_repositories(&names.repo, target_path).await {
        Ok(checkouts) => checkouts,
        Err(error) => {
            return Ok(answer(
                names,
                target_name,
                super::failure(guard_error(error)),
            ));
        }
    };
    let repositories = Repositories {
        project: &project,
        target: linked_target.as_ref().unwrap_or(&project),
        target_worktree: target_name,
    };
    let identity = match project.repository_id().await {
        Ok(identity) => identity,
        Err(error) => {
            return Ok(answer(
                names,
                target_name,
                super::failure(guard_error(error)),
            ));
        }
    };
    let Some(lock) =
        crate::checkout_locks::target(home, identity).map_err(DomainError::internal)?
    else {
        return Ok(answer(
            names,
            target_name,
            super::failure("Target checkout is busy"),
        ));
    };
    with_mutation_locks(vec![lock], async {
        #[cfg(feature = "checkout-merge-test-support")]
        {
            authority.check().await?;
            crate::checkout_merge_test::admitted();
        }
        let result = perform(names, &repositories, authority, &mut effects).await;
        if matches!(result, Err(Stop::Unsettled))
            || effects
                .restore(repositories.target, authority)
                .await
                .is_err()
        {
            return Ok(unsettled(names, target_name, &effects));
        }
        let (mode, sha, mark) = match result {
            Ok(landed) => landed,
            Err(Stop::Refused(details)) => {
                return Ok(answer(names, target_name, with_stash(details, &effects)));
            }
            Err(Stop::Denied(error)) => return Err(error),
            Err(Stop::Unsettled) => return Ok(unsettled(names, target_name, &effects)),
        };
        let cutover = match names.cutover_required(authority.pool, task).await {
            Ok(cutover) => cutover,
            Err(_) => return Ok(unsettled(names, target_name, &effects)),
        };
        if project.current().is_err()
            || repositories
                .target
                .oid(&names.target_ref())
                .await
                .as_deref()
                != Ok(sha.as_str())
            || authority.check().await.is_err()
        {
            return Ok(unsettled(names, target_name, &effects));
        }
        if mark && !matches!(authority.settle().await, Ok(true)) {
            return Ok(unsettled(names, target_name, &effects));
        }
        let mut details = json!({
            "message": format!("Merged {} into local {}", names.source, names.target),
            "landing": mode,
            "merged": true,
            "pushed": false,
            "merge_sha": sha,
            "target_head_sha": sha,
            "commit_sha": sha,
            "cutover_required": cutover,
        });
        if cutover {
            details["changed_schema_identity_path"] = json!(SCHEMA_IDENTITY_PATH);
            details["cutover_command"] = json!(CUTOVER_COMMAND);
        }
        Ok(answer(names, target_name, with_stash(details, &effects)))
    })
    .await
}

async fn perform(
    names: &Names,
    repositories: &Repositories<'_>,
    authority: &WorktreeAuthority<'_>,
    effects: &mut Effects,
) -> Result<(&'static str, String, bool), Stop> {
    let target = repositories.target;
    let original_branch = target.branch().await?;
    let mut source_head = target.oid(&names.source_ref()).await?;
    target.no_operation().await?;
    if original_branch != names.target {
        if let Some(path) = repositories.target_worktree {
            return Err(Stop::Refused(super::failure(format!(
                "Target branch '{}' is registered at '{path}', but that checkout is on '{original_branch}'",
                names.target
            ))));
        }
        let switched = effects
            .run(target, authority, Change::Switch(&names.target))
            .await?;
        if !succeeded(&switched) {
            return Err(Stop::Unsettled);
        }
        effects.original_branch = Some(original_branch);
    }
    let target_head = target.oid("HEAD").await?;
    let (stage, stash) = inspect_target(target, &source_head).await?;
    if stash {
        let marker = format!("gobby-merge-{}", Uuid::new_v4());
        effects.stash_named(target, authority, &marker).await?;
    }

    let mode = if stage.is_empty() {
        let late = WorktreeWrite(authority);
        merge_step(
            target,
            &late,
            effects,
            &target_head,
            &source_head,
            None,
            None,
        )
        .await?;
        "merge"
    } else {
        let index = target.index_entries().await?;
        if !target.is_ancestor(&target_head, &source_head).await? {
            let source_path = PathBuf::from(&names.worktree);
            let source = GuardedCheckout::open_landing(&source_path, MERGE_TIMEOUT).await?;
            if !repositories.project.owns_repository_of(&source)
                || source.branch().await? != names.source
                || source.oid("HEAD").await? != source_head
            {
                return Err(GitVerificationError::RefusedCheckout.into());
            }
            source.idle().await?;
            merge_step(
                &source,
                authority,
                effects,
                &source_head,
                &target_head,
                Some("sync-into-branch"),
                None,
            )
            .await?;
            source_head = source.oid("HEAD").await.map_err(|_| Stop::Unsettled)?;
        }
        #[cfg(feature = "checkout-merge-test-support")]
        crate::checkout_merge_test::before(
            crate::checkout_merge_test::Effect::WorktreeBeforeFastForward,
        )
        .await;
        let late = WorktreeWrite(authority);
        let output = effects
            .run_at(
                target,
                &late,
                Change::FastForward(&source_head),
                &target_head,
                None,
            )
            .await?;
        let final_index = target.index_entries().await.map_err(|_| Stop::Unsettled)?;
        if !succeeded(&output)
            || staged_entries(&final_index, &stage) != staged_entries(&index, &stage)
        {
            return Err(Stop::Unsettled);
        }
        "fast-forward"
    };

    let settled = async {
        target.current()?;
        let sha = target.oid(&names.target_ref()).await?;
        if target.branch().await? != names.target || !target.is_ancestor(&source_head, &sha).await?
        {
            return Err(GitVerificationError::RefusedCheckout);
        }
        let mark = if names.source == names.branch && names.target == names.base {
            true
        } else {
            let branch = target.oid(&format!("refs/heads/{}", names.branch)).await?;
            let base = target.oid(&format!("refs/heads/{}", names.base)).await?;
            target.is_ancestor(&branch, &base).await?
        };
        Ok((mode, sha, mark))
    }
    .await;
    settled.map_err(|_| Stop::Unsettled)
}

struct WorktreeWrite<'a>(&'a WorktreeAuthority<'a>);

impl CheckoutAuthority for WorktreeWrite<'_> {
    type Error = DomainError;

    async fn check(&self) -> Result<(), DomainError> {
        #[cfg(feature = "checkout-merge-test-support")]
        crate::checkout_merge_test::before(crate::checkout_merge_test::Effect::WorktreeMerge).await;
        self.0.check().await
    }
}

pub(super) async fn inspect_target(
    target: &GuardedCheckout,
    source_head: &str,
) -> Result<(Vec<String>, bool), Stop> {
    target.preflight(source_head).await?;
    let stage = target.staged_paths().await?;
    let records = target.status().await?;
    let dirty = status_paths(&records)?;
    let changed = target.incoming_paths(source_head).await?;
    let mut overlapping: Vec<_> = dirty
        .iter()
        .filter_map(|(path, _)| (!is_gobby(path)).then_some(*path))
        .chain(stage.iter().map(String::as_str))
        .filter(|dirty| changed.iter().any(|incoming| overlaps(dirty, incoming)))
        .collect();
    overlapping.sort_unstable();
    overlapping.dedup();
    if !overlapping.is_empty() {
        let dirty_files: Vec<_> = dirty
            .iter()
            .filter_map(|(path, entry)| (!is_gobby(path)).then_some(*entry))
            .collect();
        return Err(Stop::Refused(json!({
            "success": false,
            "error": "Target checkout has uncommitted changes that overlap merge",
            "dirty_files": dirty_files,
            "overlapping_dirty_paths": overlapping,
        })));
    }
    let stash = dirty
        .iter()
        .any(|(path, line)| is_gobby(path) && !line.starts_with("??"))
        && !stage.iter().any(|path| is_gobby(path));
    Ok((stage, stash))
}

pub(super) fn staged_entries<'a>(index: &'a str, paths: &[String]) -> Vec<&'a str> {
    index
        .split_terminator('\0')
        .filter(|entry| {
            entry
                .split_once('\t')
                .is_some_and(|(_, path)| paths.iter().any(|staged| staged == path))
        })
        .collect()
}

pub(super) async fn merge_step(
    checkout: &GuardedCheckout,
    authority: &impl CheckoutAuthority<Error = DomainError>,
    effects: &mut Effects,
    original: &str,
    incoming: &str,
    step: Option<&str>,
    reflog: Option<&str>,
) -> Result<(), Stop> {
    let output = effects
        .run_at(
            checkout,
            authority,
            Change::Merge(incoming),
            original,
            reflog,
        )
        .await?;
    if succeeded(&output) {
        return Ok(());
    }
    let conflicts = checkout
        .conflict_paths()
        .await
        .map_err(|_| Stop::Unsettled)?;
    if conflicts.is_empty() {
        return Err(Stop::Unsettled);
    }
    checkout.reserve_recovery();
    let aborted = effects
        .run(
            checkout,
            authority,
            Change::AbortMerge { original, incoming },
        )
        .await
        .map_err(|_| Stop::Unsettled)?;
    if !succeeded(&aborted)
        || checkout.no_operation().await.is_err()
        || checkout.oid("HEAD").await.as_deref() != Ok(original)
    {
        return Err(Stop::Unsettled);
    }
    let mut details = json!({
        "success": false,
        "has_conflicts": true,
        "merged": false,
        "conflicted_files": conflicts,
        "message": format!("Merge conflicts detected in {} file(s). Use gobby-merge tools to resolve.", conflicts.len()),
    });
    if let Some(step) = step {
        details["step"] = json!(step);
    }
    Err(Stop::Refused(details))
}
