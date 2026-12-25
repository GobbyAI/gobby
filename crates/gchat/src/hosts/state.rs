//! Provider clients retain a lookup, not a turn's authority.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::ProviderHost;
use crate::lifecycle::LifecycleError;
use crate::turn_hooks::{ToolRefusal, TurnHooks};

pub(super) struct Session {
    pub provider: Arc<dyn ProviderHost>,
    pub model: Option<String>,
    active: Mutex<Option<ActiveTurn>>,
}

struct ActiveTurn {
    request_id: String,
    hooks: TurnHooks,
}

impl Session {
    pub fn new(provider: Arc<dyn ProviderHost>, model: Option<String>) -> Self {
        Self {
            provider,
            model,
            active: Mutex::new(None),
        }
    }

    fn active(&self) -> MutexGuard<'_, Option<ActiveTurn>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn callbacks(self: &Arc<Self>) -> Callbacks {
        Callbacks {
            session: Arc::downgrade(self),
        }
    }

    pub fn install<'a>(
        &'a self,
        request_id: &'a str,
        hooks: TurnHooks,
    ) -> Result<TurnGuard<'a>, ToolRefusal> {
        let mut active = self.active();
        if active.is_some() {
            return Err(ToolRefusal::Stopped);
        }
        *active = Some(ActiveTurn {
            request_id: request_id.into(),
            hooks,
        });
        Ok(TurnGuard {
            session: self,
            request_id,
        })
    }
}

pub(super) struct TurnGuard<'a> {
    session: &'a Session,
    request_id: &'a str,
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.session.active();
        if active
            .as_ref()
            .is_some_and(|turn| turn.request_id == self.request_id)
        {
            *active = None;
        }
    }
}

#[derive(Clone)]
pub struct Callbacks {
    session: Weak<Session>,
}

impl Callbacks {
    pub async fn prompt_delivered(&self, _request_id: &str) -> Result<(), LifecycleError> {
        Err(LifecycleError::Unavailable)
    }

    pub fn hooks(&self, request_id: &str) -> Result<TurnHooks, ToolRefusal> {
        let session = self.session.upgrade().ok_or(ToolRefusal::Stopped)?;
        let active = session.active();
        active
            .as_ref()
            .filter(|turn| turn.request_id == request_id)
            .map(|turn| turn.hooks.clone())
            .ok_or(ToolRefusal::Stopped)
    }
}
