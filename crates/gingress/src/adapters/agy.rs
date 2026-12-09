//! AGY hook adapter contract.

use std::fmt;
use std::io::{self, Read, Seek};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::event::{HookEvent, HookResponse};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::degradation::{ContextEffect, ContextError, ContextPiece};
use super::help_routing::HelpRouting;
use crate::envelope::AdapterDelivery;

/// Startup claim admitted by the caller's preflight.
#[derive(Clone, Eq, PartialEq)]
pub struct AgyStartupClaim {
    pub session_id: Uuid,
    pub generation: i64,
    pub owner_token: String,
}

/// Trusted admission facts supplied by the caller, independently of the native body.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct AgyAdmission {
    pub startup_claim: Option<AgyStartupClaim>,
    pub hint_rejected: bool,
}

pub struct AgyDispatch {
    pub response: HookResponse,
    pub platform_session_id: Option<String>,
}

pub trait AgyStartEffects {
    fn stage_clear_help_deferred_activation(&mut self, platform_session_id: &str);
}

#[derive(Debug)]
pub enum AgyError {
    Io(io::Error),
    Context(ContextError),
    Dispatch(String),
}

impl fmt::Display for AgyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Context(error) => write!(formatter, "{error}"),
            Self::Dispatch(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for AgyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Context(error) => Some(error),
            Self::Dispatch(_) => None,
        }
    }
}

impl From<io::Error> for AgyError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ContextError> for AgyError {
    fn from(error: ContextError) -> Self {
        Self::Context(error)
    }
}

pub struct AgyAdapter<'a> {
    _origin: EpochScope,
    _admission: AgyAdmission,
    _help: &'a dyn HelpRouting,
}

impl<'a> AgyAdapter<'a> {
    pub fn new(origin: EpochScope, admission: AgyAdmission, help: &'a dyn HelpRouting) -> Self {
        Self {
            _origin: origin,
            _admission: admission,
            _help: help,
        }
    }

    pub fn translate_event<B: NodeCheckoutBackend, R: Read + Seek>(
        &self,
        _delivery: &AdapterDelivery<'_>,
        _checkout: &mut CheckoutReads<'_, B>,
        _transcript: Option<&mut R>,
    ) -> io::Result<Option<HookEvent>> {
        Ok(None)
    }

    pub fn translate_response(
        &self,
        _hook_type: &str,
        _response: HookResponse,
    ) -> Result<Map<String, Value>, ContextError> {
        Ok(Map::new())
    }

    pub fn render_with_context(
        &self,
        _hook_type: &str,
        _response: &HookResponse,
        _pending: Option<Vec<ContextPiece>>,
        _limit: usize,
        _effect: impl FnMut(ContextEffect) -> Result<(), String>,
    ) -> Result<Map<String, Value>, ContextError> {
        Ok(Map::new())
    }

    pub fn handle_invocation<B: NodeCheckoutBackend, R: Read + Seek>(
        &self,
        _delivery: &AdapterDelivery<'_>,
        _checkout: &mut CheckoutReads<'_, B>,
        _transcript: Option<&mut R>,
        _dispatch: impl FnMut(HookEvent) -> Result<AgyDispatch, AgyError>,
        _effects: Option<&mut dyn AgyStartEffects>,
    ) -> Result<Value, AgyError> {
        Ok(Value::Object(Map::new()))
    }
}
