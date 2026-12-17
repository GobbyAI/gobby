//! The claim gate a machine-bearer hook passes before its handler runs.
//!
//! The caller resolves every input: the verified front-door machine, the hook's
//! provider thread, whether the hook starts or ends its session, and the attested
//! claimant. This module only composes them into the CLI claim decision and keeps the
//! hook body's `terminal_context.parent_pid` in step with it, so a row never names an
//! owner the decision did not prove.

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};

use super::cli_claim::{
    ClaimDecision, Claimant, CliClaimStore, ProcessLiveness, SessionRevival, decide_cli_claim,
};
use super::coordinator::StartupKey;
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
    Box::pin(async move {
        // An agent run is owned by its run, and the Git guard is no CLI: neither owns,
        // pins or mints a session row of its own.
        if input.agent_run || input.git_source {
            return Ok(None);
        }
        let (Some(machine_id), Some(source), Some(external_id), Some(body)) = (
            input.machine,
            input.source.and_then(SessionSource::from_wire),
            input.external_id,
            input_data.as_object_mut(),
        ) else {
            return Ok(None);
        };
        let key = StartupKey {
            machine_id,
            source,
            external_id,
        };
        // A CLI that is leaving has no session to bring back.
        let revival = (!input.end).then_some(ports.revival);
        let decision = decide_cli_claim(
            ports.store,
            ports.liveness,
            revival,
            input.claimant,
            key,
            input.start,
        )
        .await?;
        let owner = match decision {
            ClaimDecision::Proven(cli) => Some(cli.cli_pid()),
            ClaimDecision::Unproven => None,
            ClaimDecision::Refused(_) => return Ok(Some(decision)),
        };
        let context = body
            .entry("terminal_context")
            .or_insert_with(|| Value::Object(Map::new()));
        if !context.is_object() {
            *context = Value::Object(Map::new());
        }
        if let Value::Object(context) = context {
            match owner {
                Some(pid) => {
                    context.insert("parent_pid".into(), pid.into());
                }
                None => {
                    context.remove("parent_pid");
                }
            }
        }
        Ok(Some(decision))
    })
}

#[cfg(test)]
mod tests;
