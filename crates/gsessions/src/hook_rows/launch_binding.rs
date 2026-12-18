use chrono::Utc;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use super::{HookMutationScope, HookRows, MappingKey, cacheable, locked_row};
use crate::mutate::SessionLock;

#[derive(Clone, Copy)]
pub enum HookLaunchRowKind {
    Terminal,
    WebChat,
}

impl HookLaunchRowKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::WebChat => "web_chat",
        }
    }
}

#[derive(Clone, Copy)]
pub struct HookLaunchBinding<'a> {
    pub session_id: Uuid,
    pub scope: HookMutationScope,
    pub source: &'a str,
    pub kind: HookLaunchRowKind,
    pub expected_external_id: &'a str,
    pub observed_external_id: &'a str,
}

/// The previous external ID must come from a verified compact witness.
#[derive(Clone, Copy)]
pub struct HookLaunchRotation<'a> {
    pub session_id: Uuid,
    pub scope: HookMutationScope,
    pub source: &'a str,
    pub kind: HookLaunchRowKind,
    pub previous_external_id: &'a str,
    pub observed_external_id: &'a str,
}

impl<'a> HookLaunchRotation<'a> {
    fn binding(self) -> HookLaunchBinding<'a> {
        HookLaunchBinding {
            session_id: self.session_id,
            scope: self.scope,
            source: self.source,
            kind: self.kind,
            expected_external_id: self.previous_external_id,
            observed_external_id: self.observed_external_id,
        }
    }
}

/// Cache work that is safe to apply only after the caller commits.
pub struct HookCacheRefresh {
    session_id: Uuid,
    machine_id: Uuid,
    key: MappingKey,
}

impl HookCacheRefresh {
    pub(super) fn for_row(row: &crate::model::SessionRow) -> Self {
        Self {
            session_id: row.id,
            machine_id: row.machine_id,
            key: MappingKey::new(
                &row.external_id,
                &row.source,
                row.project_id,
                &row.session_type,
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum LaunchChange {
    Bind,
    Rotate,
}

impl HookRows<'_> {
    /// Bind an unbound launch row or confirm its current binding matches the request.
    pub async fn bind_launch(&self, request: HookLaunchBinding<'_>) -> Result<bool, DomainError> {
        self.commit_launch_change(request, LaunchChange::Bind).await
    }

    pub async fn rotate_launch(
        &self,
        request: HookLaunchRotation<'_>,
    ) -> Result<bool, DomainError> {
        self.commit_launch_change(request.binding(), LaunchChange::Rotate)
            .await
    }

    /// Stage a rotation in the caller's transaction. Apply the returned refresh after commit.
    pub async fn rotate_launch_in(
        &self,
        tx: &Transaction<'_>,
        request: HookLaunchRotation<'_>,
    ) -> Result<Option<HookCacheRefresh>, DomainError> {
        change_launch_in(tx, request.binding(), LaunchChange::Rotate)
            .await
            .map_err(DomainError::internal)
    }

    /// Refresh the mapping if this binding is still current after the caller's commit.
    pub async fn apply_cache_refresh(&self, refresh: HookCacheRefresh) {
        let result: Result<(), TransactionError> = self
            .pool
            .transaction(None, async |tx| {
                let key = refresh.key;
                if let Some(row) = locked_row(tx, refresh.session_id).await?
                    && row.machine_id == refresh.machine_id
                    && row.project_id == key.project_id
                    && row.source == key.source
                    && row.session_type == key.session_type
                    && row.external_id == key.external_id
                    && cacheable(&row)
                {
                    self.cache_mapping(key, row.id, true);
                }
                Ok(())
            })
            .await;
        if let Err(error) = result {
            tracing::debug!(%error, "Failed to refresh hook launch binding cache");
        }
    }

    async fn commit_launch_change(
        &self,
        request: HookLaunchBinding<'_>,
        change: LaunchChange,
    ) -> Result<bool, DomainError> {
        let refresh = self
            .pool
            .transaction(None, async |tx| change_launch_in(tx, request, change).await)
            .await
            .map_err(DomainError::internal)?;
        let Some(refresh) = refresh else {
            return Ok(false);
        };
        self.apply_cache_refresh(refresh).await;
        Ok(true)
    }
}

async fn change_launch_in(
    tx: &Transaction<'_>,
    request: HookLaunchBinding<'_>,
    change: LaunchChange,
) -> Result<Option<HookCacheRefresh>, TransactionError> {
    // A bind or rotation can move a row onto a thread, so it holds the target thread's
    // registration lock, as every row creation and the resume rebind do: registration
    // lock first, then the row lock, the rebind's order. A held lock is not re-taken.
    tx.acquire_lock(&SessionLock::Registration {
        external_id: request.observed_external_id,
        source: request.source,
        session_type: request.kind.as_str(),
    })
    .await?;
    let Some(row) = locked_row(tx, request.session_id).await? else {
        return Ok(None);
    };
    if !request.scope.matches(&row)
        || row.source != request.source
        || row.session_type != request.kind.as_str()
        || !cacheable(&row)
    {
        return Ok(None);
    }

    let already_bound = row.external_id == request.observed_external_id;
    let eligible = match change {
        LaunchChange::Bind => {
            let mut buffer = Uuid::encode_buffer();
            let unbound: &str = row.id.as_hyphenated().encode_lower(&mut buffer);
            row.external_id == request.expected_external_id
                && (already_bound || row.external_id == unbound)
        }
        LaunchChange::Rotate => already_bound || row.external_id == request.expected_external_id,
    };
    if !eligible {
        return Ok(None);
    }
    if !already_bound {
        let updated = tx
            .execute(
                "UPDATE sessions SET external_id = $2, updated_at = $3 WHERE id = $1",
                &[&row.id, &request.observed_external_id, &Utc::now()],
            )
            .await?;
        if updated == 0 {
            return Ok(None);
        }
    }
    Ok(Some(HookCacheRefresh {
        session_id: row.id,
        machine_id: row.machine_id,
        key: MappingKey::new(
            request.observed_external_id,
            &row.source,
            row.project_id,
            &row.session_type,
        ),
    }))
}
