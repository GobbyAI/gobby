//! Who may start, stop or promote the daemon: the one refusal that every caller asks.

#[cfg(test)]
use std::{ffi::OsString, path::PathBuf};

pub fn refusal(_operation: &str, _inherited_agent_token: bool) -> Option<&'static str> {
    Some("spawned_agent_refused")
}

#[cfg(test)]
fn is_spawned(_inherited_agent_token: bool, _read: impl Fn(&str) -> Option<OsString>) -> bool {
    false
}

#[cfg(test)]
fn refusal_with(
    _operation: &str,
    _spawned: bool,
    _account_home: impl FnOnce() -> Option<PathBuf>,
) -> Option<&'static str> {
    Some("spawned_agent_refused")
}

#[cfg(test)]
mod tests;
