//! A system whose process table Gobby does not read. Every answer is "cannot be read".

use std::path::PathBuf;

pub(super) fn process_facts(_pid: u32) -> Option<super::ProcessFacts> {
    None
}

pub(super) fn process_ids() -> Option<Vec<u32>> {
    None
}

pub(super) fn start_time(_pid: u32) -> Option<f64> {
    None
}

#[cfg(unix)]
pub(super) fn effective_uid(_pid: u32) -> Option<u32> {
    None
}

pub(super) fn process_state(_pid: u32) -> super::ProcessState {
    super::ProcessState::Unreadable
}

pub(super) fn cmdline(_pid: u32) -> Option<Vec<String>> {
    None
}

pub(super) fn terminal_facts(_pid: u32) -> Option<super::TerminalFacts> {
    None
}

pub(super) fn environment_match(
    _pid: u32,
    _name: &str,
    _expected: &str,
) -> super::EnvironmentMatch {
    super::EnvironmentMatch::Unreadable
}

pub(super) fn environment_value(_pid: u32, _name: &str) -> Option<Option<String>> {
    None
}

pub(super) fn cwd(_pid: u32) -> Option<PathBuf> {
    None
}

pub(super) fn parents() -> Option<Vec<(u32, u32)>> {
    None
}

pub(super) fn is_alive(_pid: u32) -> bool {
    false
}

pub(super) fn listening_on(_port: u16) -> Option<Vec<u32>> {
    None
}
