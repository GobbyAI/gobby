use std::sync::Arc;

use gobby_chat::hosts::ports::{HostPorts, StoredChat};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

pub(super) struct StoredPorts;

impl StoredPorts {
    pub(super) fn new(
        _pool: Arc<Pool>,
        _machine: Uuid,
        _config: watch::Receiver<ConfigEpoch>,
        _status_sink: StatusSink,
    ) -> Self {
        Self
    }
}

impl HostPorts for StoredPorts {
    fn read<'a>(
        &'a self,
        _conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn activate<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _cleared_external_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }

    fn clear<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }

    fn persist_approval<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _key: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err("Chat target is unavailable".into()) })
    }

    fn global_rules(&self) -> Option<Value> {
        None
    }

    fn set_context_route<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err("Chat target is unavailable".into()) })
    }

    fn plan_timed_out<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err("Chat target is unavailable".into()) })
    }
}
