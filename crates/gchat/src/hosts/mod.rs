//! Shared host boundary for native chat providers.
use std::collections::HashMap;
use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;

use crate::ws_decisions::{DecisionError, DecisionHost, DecisionOutcome, DecisionRequest};
use crate::ws_reconnect::{ReconnectHost, ReconnectSnapshot};
use crate::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest, TurnSession,
};

mod acp;
mod agy;
mod claude;
mod codex;
mod droid;
pub mod interactions;
pub mod ports;
pub mod state;

use ports::HostPorts;
use state::Callbacks;

const UNAVAILABLE: &str = "Chat provider unavailable";

pub enum StopOutcome {
    Stopped,
    AlreadyGone,
}

pub trait ProviderHost: Send + Sync {
    fn start<'a>(&'a self, _request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn stream<'a>(
        &'a self,
        _request: &'a TurnRequest,
        _output: &'a mut TurnOutput<'_>,
        _callbacks: Callbacks,
    ) -> BoxFut<'a, Result<TurnCompletion, String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn interrupt<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn switch_model<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn stop<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Result<StopOutcome, String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }
}

pub struct ChatHosts {
    _ports: Arc<dyn HostPorts>,
    _providers: HashMap<&'static str, Arc<dyn ProviderHost>>,
}

impl ChatHosts {
    pub fn new(ports: Arc<dyn HostPorts>) -> Self {
        Self::with_providers(
            ports,
            HashMap::from([
                ("claude", Arc::new(claude::Host) as Arc<dyn ProviderHost>),
                ("codex", Arc::new(codex::Host)),
                ("grok", Arc::new(acp::Host)),
                ("droid", Arc::new(droid::Host)),
                ("agy", Arc::new(agy::Host)),
            ]),
        )
    }

    pub fn with_providers(
        ports: Arc<dyn HostPorts>,
        providers: HashMap<&'static str, Arc<dyn ProviderHost>>,
    ) -> Self {
        Self {
            _ports: ports,
            _providers: providers,
        }
    }

    pub async fn switch_model(&self, _target: &TurnIdentity, _model: &str) -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }

    pub fn callbacks(&self, _target: &TurnIdentity) -> Option<Callbacks> {
        None
    }
}

impl TurnHost for ChatHosts {
    fn resolve<'a>(
        &'a self,
        _conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async { Ok(None) })
    }

    fn prepare<'a>(&'a self, _request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn stream<'a>(
        &'a self,
        _request: &'a TurnRequest,
        _output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }

    fn end<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Err(UNAVAILABLE.into()) })
    }
}

impl DecisionHost for ChatHosts {
    fn resolve<'a>(
        &'a self,
        _caller: &'a Caller,
        _request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        Box::pin(async { Ok(DecisionOutcome::NotPending) })
    }
}

impl ReconnectHost for ChatHosts {
    fn pending<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>> {
        Box::pin(async { None })
    }
}

#[cfg(test)]
mod tests;
