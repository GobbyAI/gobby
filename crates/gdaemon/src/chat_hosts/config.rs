use std::sync::Arc;

use gobby_chat::hosts::ChatHosts;
use gobby_chat::ws_config::{
    AttachedConfig, ConfigEffect, ConfigError, ConfigHost, ConfigWorktree, PersonaDelivery,
    WorktreeSelector,
};
use gobby_core::admission::Caller;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use crate::wake_host::TerminalRoute;

pub(super) struct ConfigPorts;

impl ConfigPorts {
    pub(super) fn new(
        _pool: Arc<Pool>,
        _machine: Uuid,
        _hosts: Arc<ChatHosts>,
        _terminal: Arc<dyn TerminalRoute>,
        _status_sink: StatusSink,
    ) -> Self {
        Self
    }
}

fn unavailable() -> ConfigError {
    ConfigError {
        code: "ERROR",
        message: "Chat configuration is unavailable".into(),
    }
}

impl ConfigHost for ConfigPorts {
    fn attached<'a>(
        &'a self,
        _caller: &'a Caller,
        _session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>> {
        Box::pin(async { Ok(None) })
    }

    fn worktree<'a>(
        &'a self,
        _caller: &'a Caller,
        _project_id: Option<&'a str>,
        _selector: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn validate_agent<'a>(
        &'a self,
        _caller: &'a Caller,
        _project_id: Option<&'a str>,
        _provider: Option<&'a str>,
        _name: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn apply<'a>(
        &'a self,
        _caller: &'a Caller,
        _effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn dispatch_persona<'a>(
        &'a self,
        _caller: &'a Caller,
        _session_id: &'a str,
        _terminal_id: &'a str,
        _name: &'a str,
    ) -> BoxFut<'a, PersonaDelivery> {
        Box::pin(async { PersonaDelivery::Failed })
    }
}
