use std::sync::atomic::{AtomicBool, Ordering};

use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;

use crate::ws_config::{
    AttachedConfig, ConfigEffect, ConfigError, ConfigHost, ConfigWorktree, PersonaDelivery,
    WorktreeSelector,
};

#[derive(Default)]
pub(super) struct ModeConfig {
    refuse_persist: AtomicBool,
}

impl ModeConfig {
    pub(super) fn refuse_persist(&self, refuse: bool) {
        self.refuse_persist.store(refuse, Ordering::Relaxed);
    }
}

fn unavailable() -> ConfigError {
    ConfigError {
        code: "FIXTURE_CONFIG",
        message: "Fixture mode persistence unavailable".into(),
    }
}

impl ConfigHost for ModeConfig {
    fn attached<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>> {
        Box::pin(async { Ok(None) })
    }

    fn worktree<'a>(
        &'a self,
        _: &'a Caller,
        _: Option<&'a str>,
        _: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn validate_agent<'a>(
        &'a self,
        _: &'a Caller,
        _: Option<&'a str>,
        _: Option<&'a str>,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async { Ok(()) })
    }

    fn apply<'a>(
        &'a self,
        _: &'a Caller,
        effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async move {
            if matches!(effect, ConfigEffect::PersistModeVariables { .. })
                && self.refuse_persist.load(Ordering::Relaxed)
            {
                Err(unavailable())
            } else {
                Ok(())
            }
        })
    }

    fn dispatch_persona<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, PersonaDelivery> {
        Box::pin(async { PersonaDelivery::Failed })
    }
}
