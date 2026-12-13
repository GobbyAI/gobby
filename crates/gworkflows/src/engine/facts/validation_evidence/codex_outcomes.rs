//! Native Codex command outcomes from positioned transcript events.

use gobby_sessions::execution_chain::chain::CodexNestedExecOutcome;

use super::RunAssembly;

impl RunAssembly<'_> {
    pub(super) fn consume_codex_outcome(&mut self, _outcome: CodexNestedExecOutcome) {}
}
