//! Shared host boundary for native chat providers.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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

use ports::{HostPorts, StoredChat};
use state::{Callbacks, Session};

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
    ports: Arc<dyn HostPorts>,
    providers: HashMap<&'static str, Arc<dyn ProviderHost>>,
    sessions: Mutex<HashMap<TurnIdentity, Arc<Session>>>,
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
            ports,
            providers,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<TurnIdentity, Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn session(&self, target: &TurnIdentity) -> Option<Arc<Session>> {
        self.sessions().get(target).cloned()
    }

    async fn read(
        &self,
        conversation: &str,
        hint: Option<&str>,
    ) -> Result<Option<StoredChat>, String> {
        let row = self
            .ports
            .read(conversation, hint)
            .await
            .map_err(|_| UNAVAILABLE)?;
        Ok(row.filter(|row| {
            row.target.conversation_id == conversation
                && hint.is_none_or(|id| row.target.session_id == id)
        }))
    }

    pub async fn switch_model(&self, _target: &TurnIdentity, _model: &str) -> Result<(), String> {
        Err(UNAVAILABLE.into())
    }

    pub fn callbacks(&self, target: &TurnIdentity) -> Option<Callbacks> {
        self.session(target).map(|session| session.callbacks())
    }
}

impl TurnHost for ChatHosts {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            Ok(self
                .read(conversation, session_hint)
                .await?
                .map(|row| row.target))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            let target = &request.target;
            let row = self
                .read(&target.conversation_id, Some(&target.session_id))
                .await?
                .filter(|row| row.target == *target)
                .ok_or(UNAVAILABLE)?;
            let name = request
                .provider
                .as_deref()
                .or_else(|| request.pending.as_ref()?.provider.as_deref())
                .or_else(|| request.live_config.as_ref()?.provider.as_deref())
                .or(row.config.provider.as_deref())
                .ok_or(UNAVAILABLE)?;
            let provider = self.providers.get(name).ok_or(UNAVAILABLE)?;
            if self
                .session(target)
                .is_some_and(|live| !Arc::ptr_eq(&live.provider, provider))
            {
                return Err(UNAVAILABLE.into());
            }
            let started = provider.start(request).await.map_err(|_| UNAVAILABLE)?;
            if started.config.provider.as_deref() != Some(name) {
                return Err(UNAVAILABLE.into());
            }
            self.sessions()
                .entry(target.clone())
                .or_insert_with(|| Arc::new(Session::new(provider.clone(), row.model)));
            Ok(started)
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, String>> {
        Box::pin(async move {
            let session = self.session(&request.target).ok_or(UNAVAILABLE)?;
            let _guard = session
                .install(&request.request_id, output.hooks())
                .map_err(|_| UNAVAILABLE)?;
            session
                .provider
                .stream(request, output, session.callbacks())
                .await
                .map_err(|_| UNAVAILABLE.into())
        })
    }

    fn live_model(&self, target: &TurnIdentity) -> Option<String> {
        self.session(target)
            .and_then(|session| session.model.clone())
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
