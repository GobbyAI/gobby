//! Effects supplied by the owner of the session store and the daemon configuration.
use std::path::PathBuf;

use gobby_core::route_family::BoxFut;
use serde_json::Value;

use crate::ws_config::LiveConfig;
use crate::ws_turn::{TurnIdentity, TurnRequest};

use super::launch::ProviderLaunch;

pub struct StoredChat {
    pub target: TurnIdentity,
    pub config: LiveConfig,
    pub model: Option<String>,
    pub project_root: Option<PathBuf>,
    pub approved_tools: Vec<String>,
    pub ended: bool,
    pub cleared_external_id: Option<String>,
}

pub trait HostPorts: Send + Sync {
    fn read<'a>(
        &'a self,
        conversation: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>>;
    /// Prepare launch inputs from the authorized row and daemon-owned state.
    fn launch<'a>(
        &'a self,
        _provider: &'a str,
        _request: &'a TurnRequest,
        _row: &'a StoredChat,
    ) -> BoxFut<'a, Result<ProviderLaunch, String>> {
        Box::pin(async { Err(crate::turn_output::STREAM_UNAVAILABLE.into()) })
    }
    fn activate<'a>(
        &'a self,
        target: &'a TurnIdentity,
        cleared_external_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, String>>;
    /// Persist Clear after teardown. `Ok(false)` means the target row is ineligible.
    fn clear<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>>;
    /// Expire the resolved chat after teardown while retaining stored history.
    fn expire<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }
    /// Store only the approved key in one transaction. Dropping before commit
    /// leaves no write; dropping during commit leaves its outcome uncertain.
    fn persist_approval<'a>(
        &'a self,
        target: &'a TurnIdentity,
        key: &'a str,
    ) -> BoxFut<'a, Result<(), String>>;
    fn global_rules(&self) -> Option<Value>;
    fn set_context_route<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>>;
    fn plan_timed_out<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>>;
}
