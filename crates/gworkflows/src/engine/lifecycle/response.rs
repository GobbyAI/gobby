//! Response assembly (`_assemble_response`, evaluation.py:857-1000): overrides take precedence
//! over the pass's block gates, and the gates render one reason.

use serde_json::Value;

use crate::definitions::Delivery;
use crate::event::{HookDecision, HookResponse};

use super::super::pass::{BlockGate, GATE_HEADER, Outcome};
use super::recovery::Override;
use super::state::State;

/// `HANDOFF_TURN_END_PENDING_VARIABLE` (reserved_variables.py:17).
const HANDOFF_TURN_END_PENDING: &str = "_handoff_turn_end_pending";

/// The final decision inputs: the hardcoded override, the gates that survived, and the
/// lifecycle's own `mcp_call`s, which precede the pass's (core.py:403-405).
pub(super) struct Assembly<'a> {
    pub(super) decision: Override,
    pub(super) gates: &'a [BlockGate],
    pub(super) turn_end_event: bool,
    pub(super) state: &'a mut State,
    pub(super) tool_name: &'a str,
    pub(super) mcp_calls: Vec<Value>,
}

/// Build the response from the first pass's outputs. `response` already carries the first
/// pass's context, metadata and `modified_input`.
pub(super) fn assemble(
    mut response: HookResponse,
    pass_outcome: Outcome,
    assembly: Assembly<'_>,
) -> (HookResponse, Outcome) {
    let mut decision = assembly.decision;
    // evaluation.py:864-871: a pending handoff delivery allows the turn end.
    if assembly.turn_end_event
        && assembly.state.get(HANDOFF_TURN_END_PENDING) == Some(&Value::Bool(true))
    {
        decision = Override::Allow;
    }
    prepend_mcp_calls(&mut response, assembly.mcp_calls);
    let block_reason = gate_reason(assembly.gates, assembly.tool_name);
    match (decision, block_reason) {
        (Override::Block(reason), _) => {
            response.decision = HookDecision::Block;
            response.reason = Some(reason.to_owned());
        }
        (Override::Allow, _) | (Override::None, None) => {
            response.decision = HookDecision::Allow;
            response.reason = None;
        }
        (Override::None, Some(reason)) => {
            for gate in assembly.gates {
                if let Some(name) = &gate.acknowledge_variable {
                    assembly.state.set(name, Value::Bool(true));
                    if gate.delivery == Delivery::OnReceipt {
                        assembly
                            .state
                            .receipt_variables
                            .insert(name.clone(), Value::Bool(true));
                    }
                }
            }
            response.decision = HookDecision::Block;
            response.reason = Some(reason);
        }
    }
    let outcome = if response.decision == HookDecision::Block {
        scrub_block(&mut response);
        Outcome::Block
    } else if response.modified_input.is_some() {
        Outcome::Mutating
    } else if pass_outcome == Outcome::Block {
        Outcome::MatchedAllow
    } else {
        pass_outcome
    };
    (response, outcome)
}

/// A blocked call never carries an input rewrite or an approval (evaluation.py:308-314).
/// `permission_decision` stays as the pass set it.
pub(super) fn scrub_block(response: &mut HookResponse) {
    response.modified_input = None;
    response.auto_approve = false;
}

/// One gate renders its own header; several render the aggregate (evaluation.py:874-883,
/// blocked_tool_recovery.py:130-143, 258-260). Gates with a repeated reason keep the first
/// (evaluation.py:176-185).
fn gate_reason(gates: &[BlockGate], tool_name: &str) -> Option<String> {
    let mut unique: Vec<&BlockGate> = Vec::with_capacity(gates.len());
    for gate in gates {
        if !unique.iter().any(|seen| seen.reason == gate.reason) {
            unique.push(gate);
        }
    }
    match unique.as_slice() {
        [] => None,
        [gate] => Some(format!(
            "{GATE_HEADER}[{}]\n{}",
            gate.rule_name, gate.reason
        )),
        several => {
            let mut lines = vec![format!("{GATE_HEADER}[aggregated:{}-gates]", several.len())];
            let target = tool_name.trim();
            if !target.is_empty() && target != "-" {
                lines.push(format!("Multiple gates blocked while retrying {target}."));
            }
            for (index, gate) in several.iter().enumerate() {
                lines.push(format!(
                    "{}. [{}] {}",
                    index + 1,
                    gate.rule_name,
                    compact_reason(&gate.reason)
                ));
            }
            Some(lines.join("\n"))
        }
    }
}

/// `_compact_gate_reason` (blocked_tool_recovery.py:258-260).
fn compact_reason(reason: &str) -> String {
    let compact = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        "No reason supplied.".to_owned()
    } else {
        compact
    }
}

fn prepend_mcp_calls(response: &mut HookResponse, mut calls: Vec<Value>) {
    if let Some(Value::Array(pass_calls)) = response.metadata.get("mcp_calls") {
        calls.extend(pass_calls.iter().cloned());
    }
    if !calls.is_empty() {
        response
            .metadata
            .insert("mcp_calls".to_owned(), Value::Array(calls));
    }
}
