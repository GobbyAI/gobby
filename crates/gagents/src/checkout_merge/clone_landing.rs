//! Clone admission and settlement around the shared checkout landing effects.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::{
    domain_error::{DomainError, DomainErrorClass},
    durable_file::durable_replace,
    family::FamilyContext,
    git_child::with_mutation_locks,
    postgres_pool::{FenceCapture, Pool, TransactionError},
};
use gobby_source::{
    checkout_guard::{Change, ChangeError, CheckoutAuthority, GuardedCheckout, TemporaryRef},
    merge::GitVerificationError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    Kind, Located, NO_PROJECT, Principal, checkout_root, failure,
    landing::{self, Effects, Stop},
    located, name_or, succeeded,
};
use crate::checkout_sync::locate;

const TIMEOUT: Duration = Duration::from_secs(120);

struct Authority<'a> {
    pool: &'a Pool,
    fence: FenceCapture,
    caller: &'a Principal,
    machine: Uuid,
    project: Uuid,
    id: Uuid,
    root: &'a Path,
    path: &'a str,
    version: &'a str,
    source: &'a GuardedCheckout,
    target: &'a GuardedCheckout,
    project_checkout: Option<&'a GuardedCheckout>,
}

fn changed() -> DomainError {
    DomainError::new(DomainErrorClass::Forbidden, "Clone merge authority changed")
}

impl CheckoutAuthority for Authority<'_> {
    type Error = DomainError;

    async fn check(&self) -> Result<(), DomainError> {
        if self.fence.authority_lost() {
            return Err(changed());
        }
        let row = locate(
            self.pool,
            Kind::Clone,
            self.project,
            self.caller,
            self.machine,
            &self.id.to_string(),
        )
        .await?;
        if !row.is_ok_and(|row| row.version == self.version && row.path == self.path)
            || checkout_root(self.pool, self.machine, self.project)
                .await?
                .as_deref()
                != Some(self.root)
        {
            return Err(changed());
        }
        self.fence
            .clone()
            .scope(
                self.pool
                    .transaction(None, async |_| -> Result<_, TransactionError> { Ok(()) }),
            )
            .await
            .map_err(DomainError::internal)?;
        self.source.current().map_err(|_| changed())?;
        self.target.current().map_err(|_| changed())?;
        if let Some(project) = self.project_checkout {
            project.current().map_err(|_| changed())?;
        }
        Ok(())
    }
}

impl Authority<'_> {
    async fn settle(&self) -> Result<Option<DateTime<Utc>>, DomainError> {
        self.check().await?;
        self.fence
            .clone()
            .scope(
                self.pool
                    .transaction(None, async |tx| -> Result<_, TransactionError> {
                        let row = tx.query_opt(
                "UPDATE clones SET status='merged', last_sync_at=now(), updated_at=now(), \
                 cleanup_after=now()+interval '7 days' WHERE id=$1 AND project_id=$2 \
                 AND machine_id=$3 AND clone_path=$4 AND xmin::text=$5 \
                 AND status IN ('active','merged') RETURNING cleanup_after",
                &[&self.id, &self.project, &self.machine, &self.path, &self.version],
            ).await?;
                        row.map(|row| row.try_get(0))
                            .transpose()
                            .map_err(Into::into)
                    }),
            )
            .await
            .map_err(DomainError::internal)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    marker: Uuid,
    clone_id: Uuid,
    clone_path: String,
    clone_identity: Value,
    target_identity: Value,
    source_ref: String,
    target_ref: String,
    source_oid: String,
    incoming: String,
    start: String,
    snapshot: String,
    staged_index: String,
    original_branch: String,
    original_head: String,
    switched_snapshot: Option<String>,
    gobby_diff: String,
    mode: String,
    landed: Option<String>,
    stash: Option<String>,
    restored: bool,
}

impl Operation {
    fn reference(&self) -> String {
        format!(
            "refs/heads/clone-merge/{}/{}",
            self.clone_id, self.source_oid
        )
    }

    fn git_marker(&self) -> String {
        format!("gobby-clone-merge-{}", self.marker)
    }

    fn stash_marker(&self) -> String {
        format!("{}-stash", self.git_marker())
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        durable_replace(path, &serde_json::to_vec(self)?, 0o600)
    }
}

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn snapshot(target: &GuardedCheckout) -> Result<String, GitVerificationError> {
    Ok(digest(
        &serde_json::to_string(&(
            target.index_entries().await?,
            target.status().await?,
            target.tracked_diff(".").await?,
        ))
        .map_err(|_| GitVerificationError::RefusedCheckout)?,
    ))
}

async fn staged_index(target: &GuardedCheckout) -> Result<String, GitVerificationError> {
    let index = target.index_entries().await?;
    let paths = target.staged_paths().await?;
    Ok(digest(&landing::staged_entries(&index, &paths).join("\n")))
}

fn read_record(file: &Path) -> std::io::Result<Option<Operation>> {
    use rustix::fs::{Mode, OFlags, open};
    use std::fs::File;
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::MetadataExt;
    let fd = match open(
        file,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let file = File::from(fd);
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o777 != 0o600
        || metadata.len() > 16_384
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(16_385).read_to_end(&mut bytes)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn unsettled(path: &Path, reference: &str, operation: Option<&Operation>) -> Value {
    let mut result = json!({
        "success": false,
        "error_code": "merge_unsettled",
        "error": "Clone merge outcome is unsettled",
        "operation_record": path,
        "temporary_ref": reference,
        "recovery": "Inspect the operation record and temporary ref. Restore the recorded checkout state or apply the exact retained stash, then retry.",
    });
    if let Some(operation) = operation {
        if let Some(landed) = &operation.landed {
            result["merge_sha"] = json!(landed);
        }
        if let Some(stash) = &operation.stash {
            result["stash_sha"] = json!(stash);
        }
        if operation.incoming != operation.source_oid {
            result["source_sha"] = json!(operation.incoming);
        }
    }
    result
}

pub(super) async fn merge(
    context: &FamilyContext,
    project: Uuid,
    caller: &Principal,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let Located {
        pool,
        local: machine,
        checkout: row,
        fence,
    } = match located(context, project, caller, arguments, Kind::Clone, true).await? {
        Ok(admitted) => admitted,
        Err(reply) => return Ok(reply),
    };
    if fence.authority_lost() {
        return Err(changed());
    }
    let Some(branch) = row.branch.as_deref() else {
        return Ok(failure(format!(
            "Detached clone '{}' cannot be merged",
            row.id
        )));
    };
    let name = match name_or(arguments, "target_branch", "main") {
        Ok(name) => name,
        Err(reply) => return Ok(reply),
    };
    let Some(root) = checkout_root(&pool, machine, project).await? else {
        return Ok(failure(NO_PROJECT));
    };
    let status: Option<String> = pool.get().await.map_err(DomainError::internal)?.query_opt(
        "SELECT status FROM clones WHERE id=$1 AND project_id=$2 AND machine_id=$3 AND xmin::text=$4",
        &[&row.id, &project, &machine, &row.version],
    ).await.map_err(DomainError::internal)?.map(|row| row.get(0));
    match status.as_deref() {
        Some("active" | "merged") => {}
        Some(status) => return Ok(failure(format!("Clone '{}' is {status}", row.id))),
        None => return Err(changed()),
    }
    let target_path = super::worktree_path_for_branch(&root, &name)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.clone());
    let target = match GuardedCheckout::open_landing(&target_path, TIMEOUT).await {
        Ok(checkout) => checkout,
        Err(error) => return Ok(failure(landing::guard_error(error))),
    };
    let project_checkout = if target_path == root {
        None
    } else {
        let checkout = match GuardedCheckout::open_landing(&root, TIMEOUT).await {
            Ok(checkout) => checkout,
            Err(error) => return Ok(failure(landing::guard_error(error))),
        };
        if !checkout.owns_repository_of(&target) {
            return Ok(failure("Checkout failed Git safety verification"));
        }
        Some(checkout)
    };
    let identity = match target.repository_id().await {
        Ok(identity) => identity,
        Err(error) => return Ok(failure(landing::guard_error(error))),
    };
    let Some(target_lock) =
        crate::checkout_locks::target(context.home(), identity).map_err(DomainError::internal)?
    else {
        return Ok(failure("Target checkout is busy"));
    };
    let Some(clone_lock) =
        crate::checkout_locks::clone(context.home(), row.id).map_err(DomainError::internal)?
    else {
        return Ok(json!({"success":false,"error":"Clone is busy","error_code":"clone_busy"}));
    };
    let source = match GuardedCheckout::open_clone(Path::new(&row.path), TIMEOUT).await {
        Ok(source) => source,
        Err(error) => return Ok(failure(landing::guard_error(error))),
    };
    let authority = Authority {
        pool: &pool,
        fence,
        caller,
        machine,
        project,
        id: row.id,
        root: &root,
        path: &row.path,
        version: &row.version,
        source: &source,
        target: &target,
        project_checkout: project_checkout.as_ref(),
    };
    authority.check().await?;
    #[cfg(feature = "checkout-merge-test-support")]
    crate::checkout_merge_test::admitted();
    let record = crate::checkout_locks::state_directory(context.home())
        .map_err(DomainError::internal)?
        .join(format!("{machine}-{project}-{}.json", row.id));
    with_mutation_locks(
        vec![target_lock, clone_lock],
        execute(&authority, &record, branch, &name),
    )
    .await
}

fn stop(error: ChangeError<DomainError>) -> Stop {
    match error {
        ChangeError::Refused(error) => error.into(),
        ChangeError::Denied(error) => Stop::Denied(error),
        ChangeError::Unsettled => Stop::Unsettled,
    }
}

async fn execute(
    authority: &Authority<'_>,
    record: &Path,
    branch: &str,
    name: &str,
) -> Result<Value, DomainError> {
    let source_ref = format!("refs/heads/{branch}");
    let target_ref = format!("refs/heads/{name}");
    let current_source = match authority.source.oid(&source_ref).await {
        Ok(oid) => oid,
        Err(error) => return Ok(failure(landing::guard_error(error))),
    };
    let reference = format!("refs/heads/clone-merge/{}/{current_source}", authority.id);
    let mut operation = match read_record(record) {
        Err(_) => return Ok(unsettled(record, &reference, None)),
        Ok(Some(operation)) => operation,
        Ok(None) => {
            let prepared = prepare(
                authority,
                &source_ref,
                &target_ref,
                &current_source,
                &reference,
            )
            .await;
            let operation = match prepared {
                Ok(operation) => operation,
                Err(Stop::Refused(value)) => return Ok(value),
                Err(Stop::Denied(error)) => return Err(error),
                Err(Stop::Unsettled) => return Ok(unsettled(record, &reference, None)),
            };
            authority.check().await?;
            operation.save(record).map_err(DomainError::internal)?;
            operation
        }
    };
    let operation_ref = operation.reference();
    if operation.clone_id != authority.id
        || operation.clone_path != authority.path
        || operation.clone_identity != authority.source.identity()
        || operation.target_identity != authority.target.identity()
        || operation.source_ref != source_ref
        || operation.target_ref != target_ref
    {
        return Ok(unsettled(record, &operation_ref, Some(&operation)));
    }
    if current_source != operation.source_oid && current_source != operation.incoming {
        let marker = format!("{}-source", operation.git_marker());
        let witness = authority
            .source
            .recorded_landing(&source_ref, &marker)
            .await;
        let parents = authority.source.parents(&current_source).await;
        if operation.landed.is_some()
            || !witness.is_ok_and(|oid| oid.as_deref() == Some(current_source.as_str()))
            || !parents.is_ok_and(|parents| {
                parents == [operation.source_oid.as_str(), operation.start.as_str()]
            })
        {
            return Ok(unsettled(record, &operation_ref, Some(&operation)));
        }
        authority.check().await?;
        operation.incoming = current_source;
        operation.mode = "fast-forward".into();
        if operation.save(record).is_err() {
            return Ok(unsettled(record, &operation_ref, Some(&operation)));
        }
    }
    match advance(authority, record, &mut operation, branch, name).await {
        Ok(reply) => Ok(reply),
        Err(Stop::Denied(error))
            if operation.landed.is_none()
                && operation.stash.is_none()
                && operation.source_oid == operation.incoming
                && authority.target.branch().await.as_deref()
                    == Ok(operation.original_branch.as_str())
                && authority
                    .target
                    .temporary_ref(
                        &operation_ref,
                        &operation.source_oid,
                        &operation.git_marker(),
                    )
                    .await
                    == Ok(TemporaryRef::Absent) =>
        {
            Err(error)
        }
        Err(Stop::Denied(_) | Stop::Refused(_) | Stop::Unsettled) => {
            if operation.landed.is_none() {
                operation.landed = find_landing(authority.target, &operation)
                    .await
                    .ok()
                    .flatten();
            }
            if operation.stash.is_none() {
                operation.stash = authority
                    .target
                    .stash_by_marker(&operation.stash_marker())
                    .await
                    .ok()
                    .flatten();
            }
            Ok(unsettled(record, &operation_ref, Some(&operation)))
        }
    }
}

async fn prepare(
    authority: &Authority<'_>,
    source_ref: &str,
    target_ref: &str,
    source_oid: &str,
    reference: &str,
) -> Result<Operation, Stop> {
    let target = authority.target;
    target.validate_ref(target_ref).await?;
    authority.source.validate_ref(source_ref).await?;
    target.no_operation().await?;
    let start = target.oid(target_ref).await?;
    let original_branch = target.branch().await?;
    let original_head = target.oid("HEAD").await?;
    if original_branch != target_ref.trim_start_matches("refs/heads/")
        && !target.status().await?.is_empty()
    {
        return Err(Stop::Refused(failure(
            "Target checkout must be clean before switching branches",
        )));
    }
    let marker = Uuid::new_v4();
    if target
        .temporary_ref(
            reference,
            source_oid,
            &format!("gobby-clone-merge-{marker}"),
        )
        .await?
        != TemporaryRef::Absent
    {
        return Err(Stop::Refused(failure(
            "Temporary clone merge ref is not owned by this operation",
        )));
    }
    Ok(Operation {
        marker,
        clone_id: authority.id,
        clone_path: authority.path.to_owned(),
        clone_identity: authority.source.identity(),
        target_identity: target.identity(),
        source_ref: source_ref.to_owned(),
        target_ref: target_ref.to_owned(),
        source_oid: source_oid.to_owned(),
        incoming: source_oid.to_owned(),
        start,
        snapshot: snapshot(target).await?,
        staged_index: staged_index(target).await?,
        original_branch,
        original_head,
        switched_snapshot: None,
        gobby_diff: digest(&target.tracked_diff(".gobby").await?),
        mode: "merge".into(),
        landed: None,
        stash: None,
        restored: false,
    })
}

fn save(operation: &Operation, record: &Path) -> Result<(), Stop> {
    operation.save(record).map_err(|_| Stop::Unsettled)
}

async fn find_landing(
    target: &GuardedCheckout,
    operation: &Operation,
) -> Result<Option<String>, Stop> {
    let current = target.oid(&operation.target_ref).await?;
    let Some(landed) = target
        .recorded_landing(&operation.target_ref, &operation.git_marker())
        .await?
    else {
        return Ok(None);
    };
    let exact = if operation.mode == "fast-forward" {
        landed == operation.incoming && target.is_ancestor(&operation.start, &landed).await?
    } else {
        target.parents(&landed).await? == [operation.start.as_str(), operation.incoming.as_str()]
    };
    if !exact || !target.is_ancestor(&landed, &current).await? {
        return Err(Stop::Unsettled);
    }
    Ok(Some(landed))
}

async fn advance(
    authority: &Authority<'_>,
    record: &Path,
    operation: &mut Operation,
    branch: &str,
    name: &str,
) -> Result<Value, Stop> {
    let target = authority.target;
    let reference = operation.reference();
    let marker = operation.git_marker();
    let stash_marker = operation.stash_marker();
    if operation.stash.is_none() {
        operation.stash = target.stash_by_marker(&stash_marker).await?;
    }
    if operation.landed.is_none() {
        operation.landed = find_landing(target, operation).await?;
        if operation.landed.is_some() {
            authority.check().await.map_err(Stop::Denied)?;
            save(operation, record)?;
        }
    }
    target.no_operation().await.map_err(|_| Stop::Unsettled)?;
    let mut effects = Effects::default();
    let mut stashed_here = false;
    if operation.landed.is_none() {
        switch_to_target(authority, record, operation, &mut effects).await?;
        let head = target.oid("HEAD").await?;
        let expected = operation
            .switched_snapshot
            .as_ref()
            .unwrap_or(&operation.snapshot);
        if head != operation.start || &snapshot(target).await? != expected {
            return Err(Stop::Unsettled);
        }
        ensure_fetched(authority, operation, &reference, &marker).await?;
        let (stage, stash) = match landing::inspect_target(target, &operation.source_oid).await {
            Ok(state) => state,
            Err(Stop::Refused(reply)) => {
                switch_back(authority, operation, &mut effects).await?;
                cleanup(authority, record, operation, &reference, &marker).await?;
                return Ok(reply);
            }
            Err(error) => return Err(error),
        };
        if stash && operation.stash.is_none() {
            let stashed = effects.stash_named(target, authority, &stash_marker).await;
            operation.stash = effects.stash_oid().map(str::to_owned);
            save(operation, record)?;
            stashed?;
            stashed_here = operation.stash.is_some();
        }

        match land(authority, record, operation, &stage, &mut effects).await {
            Ok(()) => {}
            Err(Stop::Refused(_)) if operation.incoming != operation.source_oid => {
                return Err(Stop::Unsettled);
            }
            Err(Stop::Refused(reply)) => {
                restore(authority, operation, &mut effects, stashed_here).await?;
                switch_back(authority, operation, &mut effects).await?;
                cleanup(authority, record, operation, &reference, &marker).await?;
                return Ok(with_stash(clone_refusal(reply), operation.stash.as_deref()));
            }
            Err(error) => return Err(error),
        }
    }
    let landed = operation.landed.clone().ok_or(Stop::Unsettled)?;
    let current = target.oid(&operation.target_ref).await?;
    let proven = if landed == operation.start {
        target.is_ancestor(&operation.source_oid, &landed).await?
    } else {
        find_landing(target, operation).await?.as_deref() == Some(landed.as_str())
    };
    if !proven
        || !target.is_ancestor(&landed, &current).await?
        || staged_index(target).await? != operation.staged_index
    {
        return Err(Stop::Unsettled);
    }
    restore(authority, operation, &mut effects, stashed_here).await?;
    switch_back(authority, operation, &mut effects).await?;
    if operation.stash.is_some() && !operation.restored {
        operation.restored = true;
        save(operation, record)?;
    }
    cleanup_ref(authority, operation, &reference, &marker).await?;
    #[cfg(feature = "checkout-merge-test-support")]
    crate::checkout_merge_test::before(crate::checkout_merge_test::Effect::Settle).await;
    let cleanup_after = authority
        .settle()
        .await
        .map_err(|_| Stop::Unsettled)?
        .ok_or(Stop::Unsettled)?;
    remove_record(record)?;
    Ok(with_stash(
        json!({
            "success": true,
            "message": format!("Successfully merged {branch} into {name}"),
            "merge_sha": landed,
            "landing": operation.mode,
            "cleanup_after": cleanup_after.to_rfc3339(),
        }),
        operation.stash.as_deref(),
    ))
}

async fn switch_to_target(
    authority: &Authority<'_>,
    record: &Path,
    operation: &mut Operation,
    effects: &mut Effects,
) -> Result<(), Stop> {
    let target = authority.target;
    let branch = operation.target_ref.trim_start_matches("refs/heads/");
    if branch == operation.original_branch {
        return Ok(());
    }
    if !target.status().await?.is_empty() {
        return Err(Stop::Unsettled);
    }
    let current = target.branch().await?;
    if current == operation.original_branch {
        let result = effects
            .run_at(
                target,
                authority,
                Change::Switch(branch),
                &operation.original_head,
                None,
            )
            .await?;
        if !succeeded(&result) {
            return Err(Stop::Unsettled);
        }
    } else if current != branch {
        return Err(Stop::Unsettled);
    }
    if target.oid("HEAD").await? != operation.start {
        return Err(Stop::Unsettled);
    }
    let observed = snapshot(target).await?;
    if operation
        .switched_snapshot
        .as_ref()
        .is_some_and(|saved| *saved != observed)
    {
        return Err(Stop::Unsettled);
    }
    operation.switched_snapshot = Some(observed);
    save(operation, record)
}

async fn switch_back(
    authority: &Authority<'_>,
    operation: &Operation,
    effects: &mut Effects,
) -> Result<(), Stop> {
    let target = authority.target;
    let current = target.branch().await?;
    if current == operation.original_branch {
        return Ok(());
    }
    if current != operation.target_ref.trim_start_matches("refs/heads/")
        || !target.status().await?.is_empty()
    {
        return Err(Stop::Unsettled);
    }
    let head = target.oid("HEAD").await?;
    let output = effects
        .run_at(
            target,
            authority,
            Change::Switch(&operation.original_branch),
            &head,
            None,
        )
        .await?;
    if succeeded(&output) {
        Ok(())
    } else {
        Err(Stop::Unsettled)
    }
}

fn clone_refusal(mut reply: Value) -> Value {
    if let Some(files) = reply["conflicted_files"].as_array() {
        let count = files.len();
        reply = json!({
            "success": false,
            "has_conflicts": true,
            "conflicted_files": reply["conflicted_files"],
            "error": format!("Merge conflict in {count} files"),
            "step": reply["step"],
            "message": format!("Merge conflicts detected in {count} files. Use gobby-merge tools to resolve."),
        });
    }
    reply
}

fn with_stash(mut reply: Value, oid: Option<&str>) -> Value {
    if let Some(oid) = oid {
        reply["stash_sha"] = json!(oid);
        reply["stash_cleanup"] = json!("Review the retained stash before removing it.");
    }
    reply
}

async fn ensure_fetched(
    authority: &Authority<'_>,
    operation: &Operation,
    reference: &str,
    marker: &str,
) -> Result<(), Stop> {
    let target = authority.target;
    match target
        .temporary_ref(reference, &operation.source_oid, marker)
        .await?
    {
        TemporaryRef::Owned => return Ok(()),
        TemporaryRef::Foreign => return Err(Stop::Unsettled),
        TemporaryRef::Absent => {}
    }
    #[cfg(feature = "checkout-merge-test-support")]
    crate::checkout_merge_test::before(crate::checkout_merge_test::Effect::Fetch).await;
    authority.check().await.map_err(Stop::Denied)?;
    target
        .import_objects(
            authority.source,
            &operation.source_ref,
            &operation.source_oid,
            authority,
        )
        .await
        .map_err(stop)?;
    target
        .create_temporary_ref(authority, reference, &operation.source_oid, marker)
        .await
        .map_err(stop)
}

async fn land(
    authority: &Authority<'_>,
    record: &Path,
    operation: &mut Operation,
    stage: &[String],
    effects: &mut Effects,
) -> Result<(), Stop> {
    let target = authority.target;
    let source = authority.source;
    let marker = operation.git_marker();
    if target
        .is_ancestor(&operation.source_oid, &operation.start)
        .await?
    {
        operation.landed = Some(operation.start.clone());
        return save(operation, record);
    }
    if stage.is_empty() {
        let late = MergeAuthority(authority);
        landing::merge_step(
            target,
            &late,
            effects,
            &operation.start,
            &operation.incoming,
            Some("merge"),
            Some(&marker),
        )
        .await?;
    } else {
        let index = target.index_entries().await?;
        if operation.incoming == operation.source_oid
            && !target
                .is_ancestor(&operation.start, &operation.source_oid)
                .await?
        {
            source.idle().await?;
            source
                .import_objects(target, &operation.target_ref, &operation.start, authority)
                .await
                .map_err(stop)?;
            let source_marker = format!("{marker}-source");
            landing::merge_step(
                source,
                authority,
                effects,
                &operation.source_oid,
                &operation.start,
                Some("sync-into-branch"),
                Some(&source_marker),
            )
            .await?;
            operation.incoming = source.oid(&operation.source_ref).await?;
            operation.mode = "fast-forward".into();
            save(operation, record)?;
        }
        if operation.incoming != operation.source_oid {
            #[cfg(feature = "checkout-merge-test-support")]
            crate::checkout_merge_test::before(
                crate::checkout_merge_test::Effect::ImportSyncedSource,
            )
            .await;
            target
                .import_objects(
                    source,
                    &operation.source_ref,
                    &operation.incoming,
                    authority,
                )
                .await
                .map_err(stop)?;
        }
        operation.mode = "fast-forward".into();
        save(operation, record)?;
        let late = MergeAuthority(authority);
        let output = effects
            .run_at(
                target,
                &late,
                Change::FastForward(&operation.incoming),
                &operation.start,
                Some(&marker),
            )
            .await?;
        let final_index = target.index_entries().await.map_err(|_| Stop::Unsettled)?;
        if !succeeded(&output)
            || landing::staged_entries(&index, stage)
                != landing::staged_entries(&final_index, stage)
        {
            return Err(Stop::Unsettled);
        }
    }
    operation.landed = find_landing(target, operation).await?;
    if operation.landed.is_none() {
        return Err(Stop::Unsettled);
    }
    save(operation, record)
}

struct MergeAuthority<'a>(&'a Authority<'a>);

impl CheckoutAuthority for MergeAuthority<'_> {
    type Error = DomainError;

    async fn check(&self) -> Result<(), DomainError> {
        #[cfg(feature = "checkout-merge-test-support")]
        crate::checkout_merge_test::before(crate::checkout_merge_test::Effect::Merge).await;
        self.0.check().await
    }
}

async fn restore(
    authority: &Authority<'_>,
    operation: &Operation,
    effects: &mut Effects,
    stashed_here: bool,
) -> Result<(), Stop> {
    let Some(oid) = operation.stash.as_ref().filter(|_| !operation.restored) else {
        return Ok(());
    };
    let target = authority.target;
    if digest(&target.tracked_diff(".gobby").await?) == operation.gobby_diff {
        return Ok(());
    }
    if !stashed_here {
        return Err(Stop::Unsettled);
    }
    let expected = operation.landed.as_deref().unwrap_or(&operation.start);
    #[cfg(feature = "checkout-merge-test-support")]
    crate::checkout_merge_test::before(crate::checkout_merge_test::Effect::Restore).await;
    target.reserve_recovery();
    let restored = effects
        .run_at(target, authority, Change::ApplyStash(oid), expected, None)
        .await?;
    if !succeeded(&restored)
        || digest(&target.tracked_diff(".gobby").await?) != operation.gobby_diff
    {
        return Err(Stop::Unsettled);
    }
    Ok(())
}

async fn cleanup_ref(
    authority: &Authority<'_>,
    operation: &Operation,
    reference: &str,
    marker: &str,
) -> Result<(), Stop> {
    #[cfg(feature = "checkout-merge-test-support")]
    crate::checkout_merge_test::before(crate::checkout_merge_test::Effect::DeleteTemporaryRef)
        .await;
    match authority
        .target
        .temporary_ref(reference, &operation.source_oid, marker)
        .await?
    {
        TemporaryRef::Absent => Ok(()),
        TemporaryRef::Foreign => Err(Stop::Unsettled),
        TemporaryRef::Owned => authority
            .target
            .remove_temporary_ref(authority, reference, &operation.source_oid, marker)
            .await
            .map_err(|_| Stop::Unsettled),
    }
}

async fn cleanup(
    authority: &Authority<'_>,
    record: &Path,
    operation: &Operation,
    reference: &str,
    marker: &str,
) -> Result<(), Stop> {
    cleanup_ref(authority, operation, reference, marker).await?;
    remove_record(record)
}

fn remove_record(record: &Path) -> Result<(), Stop> {
    use std::fs::{File, remove_file};
    remove_file(record).map_err(|_| Stop::Unsettled)?;
    File::open(record.parent().ok_or(Stop::Unsettled)?)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| Stop::Unsettled)
}
