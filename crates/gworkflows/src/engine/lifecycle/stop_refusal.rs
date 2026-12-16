//! The Stop-time claimed-task reconcile refusal (workflows/hooks.py:696-712).

use serde_json::{Map, Value};

use crate::event::{HookDecision, HookResponse};

use super::super::driver::DriverOutcome;
use super::super::native_driver::PassRunner;
use super::super::pass::Outcome;
use super::state::State;

/// The source row Python audits the refusal under (hooks.py:705-711).
const RULE: &str = "reconciliation-failure";
/// hooks.py:701-704.
const REASON: &str = "Could not reconcile claimed tasks. Try again.";

/// End a Stop whose claimed-task reconcile failed, before the rule pass. The runner hears the
/// post-observer variables, whose step the source row names (block_audit.py:66-98). Python
/// returns before the post-evaluation merge (hooks.py:835-851), so nothing the observers held
/// in memory is persisted; what they wrote to the store stays.
pub(super) fn refuse(
    pass: &mut dyn PassRunner,
    data: &Map<String, Value>,
    mut state: State,
) -> DriverOutcome {
    pass.refused(RULE, data, &state.vars);
    state.eager.clear();
    let response = HookResponse {
        decision: HookDecision::Block,
        reason: Some(REASON.to_owned()),
        ..HookResponse::default()
    };
    super::outcome(response, state, Outcome::Block)
}
