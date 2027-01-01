//! Worktree row and lease authority shared by the local landing and explicit push.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use gobby_core::{
    domain_error::{DomainError, DomainErrorClass},
    postgres_pool::{FenceCapture, Pool, TransactionError},
    write_fence::StaleAuthority,
};
use gobby_source::checkout_guard::CheckoutAuthority;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;

use super::{Kind, Located, Principal, checkout_root};
use crate::checkout_sync::locate;

type RepositoryLocks = HashMap<PathBuf, Weak<AsyncMutex<()>>>;
static REPOSITORY_LOCKS: LazyLock<Mutex<RepositoryLocks>> = LazyLock::new(Mutex::default);

pub(super) async fn lock_repository(root: &Path) -> OwnedMutexGuard<()> {
    let lock = {
        let mut locks = REPOSITORY_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, lock| lock.strong_count() != 0);
        locks.get(root).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(AsyncMutex::new(()));
            locks.insert(root.to_owned(), Arc::downgrade(&lock));
            lock
        })
    };
    lock.lock_owned().await
}

pub(super) struct WorktreeAuthority<'a> {
    pub(super) pool: &'a Pool,
    project: Uuid,
    machine: Uuid,
    caller: &'a Principal,
    worktree: Uuid,
    version: &'a str,
    root: &'a Path,
    fence: FenceCapture,
}

impl<'a> WorktreeAuthority<'a> {
    pub(super) fn new(
        admitted: &'a Located,
        project: Uuid,
        caller: &'a Principal,
        root: &'a Path,
    ) -> Self {
        Self {
            pool: &admitted.pool,
            project,
            machine: admitted.local,
            caller,
            worktree: admitted.checkout.id,
            version: &admitted.checkout.version,
            root,
            fence: admitted.fence.clone(),
        }
    }

    fn check_binding(&self) -> Result<(), TransactionError> {
        if self.fence.is_current() {
            Ok(())
        } else {
            Err(StaleAuthority::revoked().into())
        }
    }

    pub(super) async fn settle(&self) -> Result<bool, DomainError> {
        self.check().await?;
        self.fence
            .clone()
            .scope(self.pool.transaction(None, async |tx| {
                let changed = tx
                    .execute(
                        "UPDATE worktrees SET status='merged',merged_at=now(),cleanup_after=now(), \
                 cleanup_target_branch=NULL,updated_at=now() WHERE id=$1 AND machine_id=$2 AND project_id=$3 \
                 AND status IS DISTINCT FROM 'deleting' AND xmin::text=$4",
                        &[&self.worktree, &self.machine, &self.project, &self.version],
                    )
                    .await?;
                self.check_binding()?;
                Ok::<_, TransactionError>(changed == 1)
            }))
            .await
            .map_err(DomainError::internal)
    }
}

impl CheckoutAuthority for WorktreeAuthority<'_> {
    type Error = DomainError;

    async fn check(&self) -> Result<(), Self::Error> {
        self.check_binding().map_err(DomainError::internal)?;
        let id = self.worktree.to_string();
        let row = locate(
            self.pool,
            Kind::Worktree,
            self.project,
            self.caller,
            self.machine,
            &id,
        )
        .await?;
        if !row.is_ok_and(|row| row.version == self.version)
            || checkout_root(self.pool, self.machine, self.project)
                .await?
                .as_deref()
                != Some(self.root)
        {
            return Err(DomainError::new(
                DomainErrorClass::Forbidden,
                "Checkout authority changed",
            ));
        }
        self.fence
            .clone()
            .scope(self.pool.transaction(None, async |_| self.check_binding()))
            .await
            .map_err(DomainError::internal)
    }
}
