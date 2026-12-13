//! Native Codex command outcomes from positioned transcript events.

use gobby_sessions::execution_chain::chain::CodexNestedExecOutcome;
use serde_json::Value;
use time::Duration;

use super::{RunAssembly, tool_basename};
use crate::engine::facts::validation_cover::ValidationOutcome;
use crate::engine::observers::arm_time;
use crate::evidence::command_equivalence::classify_validation_command_equivalence;
use crate::evidence::outcomes::{ToolExecution, tool_execution};
use crate::normalize::pyre::py_strip;

const WRAPPER_PROVENANCE: &str = "codex.functions_exec.wrapper";

impl RunAssembly<'_> {
    pub(super) fn consume_codex_outcome(&mut self, outcome: CodexNestedExecOutcome) {
        let Some(completed_at) = arm_time(&Value::String(outcome.timestamp)) else {
            return;
        };
        if self.window_start.is_some_and(|floor| completed_at < floor) {
            return;
        }
        self.order += 1;
        if py_strip(&outcome.command).is_empty() {
            return;
        }
        let call_id = outcome
            .identity
            .rsplit_once(':')
            .filter(|(_, index)| index.parse::<usize>().is_ok())
            .map(|(call_id, _)| call_id);
        let direct_pending = call_id.filter(|id| {
            self.pending
                .get(*id)
                .is_some_and(|pending| tool_basename(&pending.tool) != "exec")
        });
        let wrapper = outcome
            .result
            .get("outcome_provenance")
            .and_then(Value::as_str)
            == Some(WRAPPER_PROVENANCE);
        // A wrapper's output is command text. Its own fields supply structured proof.
        let fields = wrapper.then(|| {
            Value::Object(
                outcome
                    .result
                    .iter()
                    .filter(|(name, _)| name.as_str() != "output")
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
            )
        });
        let result = Value::Object(outcome.result);
        if tool_execution(&result, None) == ToolExecution::Unexecuted {
            return;
        }
        let run = self.build_run(
            &outcome.command,
            completed_at,
            completed_at,
            &result,
            fields.as_ref().unwrap_or(&result),
        );
        if wrapper
            && self.runs.last().is_some_and(|prior| {
                let elapsed = completed_at - prior.completed_at;
                let prior_segments = &prior.run.validation_segments;
                let segments = &run.run.validation_segments;
                prior.exit_code.is_some()
                    && (Duration::ZERO..=Duration::seconds(1)).contains(&elapsed)
                    && prior.run.output == run.run.output
                    && prior_segments
                        .iter()
                        .map(|segment| (&segment.command, &segment.categories))
                        .eq(segments
                            .iter()
                            .map(|segment| (&segment.command, &segment.categories)))
                    && (!segments.is_empty() || {
                        let core = classify_validation_command_equivalence(&prior.run.command)
                            .core_command;
                        core.is_some()
                            && core
                                == classify_validation_command_equivalence(&run.run.command)
                                    .core_command
                    })
            })
        {
            return;
        }
        if let Some(id) = direct_pending {
            if run.run.outcome == ValidationOutcome::Unknown {
                return;
            }
            self.pending.remove(id);
        }
        self.push_run(run, &result);
    }
}
