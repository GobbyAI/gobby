use gobby_core::hook_ledger::EpochScope;
use gobby_core::process_identity::table::ProcessFacts;
use serde_json::{Map, Value};

#[cfg(test)]
mod tests;

fn enrich_terminal_context(
    context: Option<&Map<String, Value>>,
    _cwd: Option<&str>,
    _scope: Option<EpochScope>,
    _inspect: impl FnMut(u32) -> Option<ProcessFacts>,
) -> Option<Map<String, Value>> {
    context.cloned()
}

fn matching_process_facts(
    _pid: u32,
    _recorded_birth: f64,
    _inspect: impl FnMut(u32) -> Option<ProcessFacts>,
) -> Option<ProcessFacts> {
    None
}
