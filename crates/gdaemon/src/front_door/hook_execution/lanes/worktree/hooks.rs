//! The provider hook setup of a new checkout. No install asset source exists yet, so the setup
//! carries no provider and the installer refuses (activation condition AC-L6-1).

use std::sync::Arc;

use crate::hook_handlers::worktree::setup::{
    ProviderHookError, ProviderHookInstalled, ProviderHookInstaller, ProviderHookRequest,
    ProviderHookSetup,
};

/// The installer with no asset source.
pub(super) struct ProjectHooks;

/// The setup a create runs: no provider, so no provider hooks are installed.
pub(super) fn setup() -> ProviderHookSetup<ProjectHooks> {
    ProviderHookSetup {
        provider: None,
        installer: Arc::new(ProjectHooks),
    }
}

impl ProviderHookInstaller for ProjectHooks {
    fn install(
        &self,
        _request: &ProviderHookRequest,
    ) -> Result<ProviderHookInstalled, ProviderHookError> {
        Err(ProviderHookError::Failed(
            "no provider hook install assets".into(),
        ))
    }
}
