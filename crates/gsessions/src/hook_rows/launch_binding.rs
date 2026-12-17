use gobby_core::domain_error::DomainError;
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

impl HookRows<'_> {
    pub async fn bind_launch(&self, _request: HookLaunchBinding<'_>) -> Result<bool, DomainError> {
        Ok(false)
    }
}
