//! The claim gate a machine-bearer hook passes before its handler runs.
//!
//! The caller resolves every input: the verified front-door machine, the hook's
//! provider thread, whether the hook starts or ends its session, and the attested
//! claimant. This module only composes them into the CLI claim decision and keeps the
//! hook body's `terminal_context.parent_pid` in step with it, so a row never names an
//! owner the decision did not prove.

use gobby_core::route_family::BoxFut;
use serde_json::Value;

use super::cli_claim::{ClaimDecision, Claimant, CliClaimStore, ProcessLiveness, SessionRevival};
use crate::pipeline::DispatchError;

/// The resolved facts about one hook.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaimHookInput<'a> {
    /// The request carries an agent-run header.
    pub agent_run: bool,
    /// The hook comes from the Git source.
    pub git_source: bool,
    /// The machine of the verified front-door identity, and only that.
    pub machine: Option<&'a str>,
    /// The body's source, as sent.
    pub source: Option<&'a str>,
    /// The provider's own id for the hook's thread.
    pub external_id: Option<&'a str>,
    /// The hook starts its session.
    pub start: bool,
    /// The hook ends its session.
    pub end: bool,
    /// The attested claimant; `None` is unresolved.
    pub claimant: Option<Claimant>,
}

/// The session owner's ports the decision reads through.
#[derive(Clone, Copy)]
pub struct ClaimPorts<'a> {
    pub store: &'a dyn CliClaimStore,
    pub liveness: &'a dyn ProcessLiveness,
    pub revival: &'a dyn SessionRevival,
}

/// Decide a machine-bearer hook's claim. `None` is the empty claim: the hook is not
/// one this gate decides, and its body is left as sent.
pub fn claim_hook<'a>(
    input: ClaimHookInput<'a>,
    ports: ClaimPorts<'a>,
    input_data: &'a mut Value,
) -> BoxFut<'a, Result<Option<ClaimDecision>, DispatchError>> {
    let _ = (input, ports, input_data);
    Box::pin(async { Err(DispatchError::SeamUnavailable) })
}

#[cfg(test)]
mod tests;
