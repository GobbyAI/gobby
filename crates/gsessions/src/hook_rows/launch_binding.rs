use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use super::{HookMutationScope, HookRows};

#[derive(Clone, Copy)]
pub enum HookLaunchRowKind {
    Terminal,
    WebChat,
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

/// Cache work that is safe to apply only after the caller commits.
pub struct HookCacheRefresh {
    _private: (),
}

impl HookRows<'_> {
    pub async fn bind_launch(&self, _request: HookLaunchBinding<'_>) -> Result<bool, DomainError> {
        Ok(false)
    }

    pub async fn rotate_launch(
        &self,
        _request: HookLaunchRotation<'_>,
    ) -> Result<bool, DomainError> {
        Ok(false)
    }

    pub async fn rotate_launch_in(
        &self,
        _tx: &Transaction<'_>,
        _request: HookLaunchRotation<'_>,
    ) -> Result<Option<HookCacheRefresh>, DomainError> {
        Ok(None)
    }

    pub async fn apply_cache_refresh(&self, _refresh: HookCacheRefresh) {}
}
