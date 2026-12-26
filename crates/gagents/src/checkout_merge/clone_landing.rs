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
    checkout_guard::{Change, CheckoutAuthority, GuardedCheckout, TemporaryRef},
    merge::GitVerificationError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    Kind, NO_PROJECT, Principal, checkout_root, failure, local_machine, locate, name_or,
    route_refusal, storage, succeeded,
    landing::{self, Effects, Stop},
};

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
        let row = locate(self.pool, Kind::Clone, self.project, self.caller, self.machine, &self.id.to_string()).await?;
        if !row.is_ok_and(|row| row.version == self.version && row.path == self.path)
            || checkout_root(self.pool, self.machine, self.project).await?.as_deref() != Some(self.root)
        {
            return Err(changed());
        }
        self.fence.clone().scope(self.pool.transaction(None, async |_| -> Result<_, TransactionError> { Ok(()) })).await.map_err(DomainError::internal)?;
        self.source.current().map_err(|_| changed())?;
        self.target.current().map_err(|_| changed())?;
        Ok(())
    }
}

impl Authority<'_> {
    async fn settle(&self) -> Result<Option<DateTime<Utc>>, DomainError> {
        self.check().await?;
        self.fence.clone().scope(self.pool.transaction(None, async |tx| -> Result<_, TransactionError> {
            let row = tx.query_opt(
                "UPDATE clones SET status='merged', last_sync_at=now(), updated_at=now(), \
                 cleanup_after=now()+interval '7 days' WHERE id=$1 AND project_id=$2 \
                 AND machine_id=$3 AND clone_path=$4 AND xmin::text=$5 \
                 AND status IN ('active','merged') RETURNING cleanup_after",
                &[&self.id, &self.project, &self.machine, &self.path, &self.version],
            ).await?;
            row.map(|row| row.try_get(0)).transpose().map_err(Into::into)
        })).await.map_err(DomainError::internal)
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
    gobby_diff: String,
    mode: String,
    landed: Option<String>,
    stash: Option<String>,
}

impl Operation {
    fn reference(&self) -> String {
        format!("refs/heads/clone-merge/{}/{}", self.clone_id, self.source_oid)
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
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

async fn snapshot(target: &GuardedCheckout) -> Result<String, GitVerificationError> {
    Ok(digest(&serde_json::to_string(&(
        target.index().await?,
        target.status().await?,
        target.tracked_diff(".").await?,
    )).map_err(|_| GitVerificationError::RefusedCheckout)?))
}

fn read_record(file: &Path) -> std::io::Result<Option<Operation>> {
    use std::fs::File;
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::MetadataExt;
    use rustix::fs::{Mode, OFlags, open};
    let fd = match open(file, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let file = File::from(fd);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.mode() & 0o777 != 0o600 || metadata.len() > 16_384 {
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
    }
    result
}

pub(super) async fn merge(
    context: &FamilyContext,
    project: Uuid,
    caller: &Principal,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let Some(reference) = arguments["clone_id"].as_str() else {
        return Ok(failure("clone_id must be a string"));
    };
    let pool = storage(context)?;
    let fence = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
    if fence.authority_lost() || (FenceCapture::current().is_some() && FenceCapture::current_for(&pool).is_none()) {
        return Err(changed());
    }
    let Some(machine) = local_machine(context) else {
        return Ok(route_refusal("machine_not_found"));
    };
    let row = match locate(&pool, Kind::Clone, project, caller, machine, reference).await? {
        Ok(row) => row,
        Err(reply) => return Ok(reply),
    };
    let Some(branch) = row.branch.as_deref() else {
        return Ok(failure(format!("Detached clone '{}' cannot be merged", row.id)));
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
    let target_path = super::worktree_path_for_branch(&root, &name).map(PathBuf::from).unwrap_or_else(|| root.clone());
    let target = match GuardedCheckout::open(&target_path, TIMEOUT).await {
        Ok(checkout) => checkout,
        Err(error) => return Ok(failure(landing::guard_error(error))),
    };
    let identity = match target.repository_id().await {
        Ok(identity) => identity,
        Err(error) => return Ok(failure(landing::guard_error(error))),
    };
    let Some(target_lock) = crate::checkout_locks::target(context.home(), identity).map_err(DomainError::internal)? else {
        return Ok(failure("Target checkout is busy"));
    };
    let Some(clone_lock) = crate::checkout_locks::clone(context.home(), row.id).map_err(DomainError::internal)? else {
        return Ok(json!({"success":false,"error":"Clone is busy","error_code":"clone_busy"}));
    };
    let source = match GuardedCheckout::open_clone(Path::new(&row.path), TIMEOUT).await {
        Ok(source) => source,
        Err(error) => return Ok(failure(landing::guard_error(error))),
    };
    let authority = Authority { pool: &pool, fence, caller, machine, project, id: row.id, root: &root, path: &row.path, version: &row.version, source: &source, target: &target };
    authority.check().await?;
    #[cfg(feature = "checkout-merge-test-support")]
    crate::checkout_merge_test::admitted();
    let record = crate::checkout_locks::state_directory(context.home()).map_err(DomainError::internal)?
        .join(format!("{machine}-{project}-{}.json", row.id));
    with_mutation_locks(vec![target_lock, clone_lock], execute(&authority, &record, branch, &name)).await
}
