//! Who may start, stop or promote the daemon: the one refusal that every caller asks.

use std::{ffi::OsString, fs::File, path::PathBuf};

const SPAWN_MARKERS: [&str; 4] = [
    "GOBBY_AGENT_RUN_ID",
    "GOBBY_MANAGED_EXECUTION_ID",
    "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
    crate::local_token::AGENT_API_TOKEN_ENV,
];

/// Returns the refusal before a daemon-wide operation makes a request or changes state.
///
/// A one-shot passes the agent token marker captured before stripping inherited identity.
/// A CLI that still has its original environment passes `false`.
pub fn refusal(operation: &str, inherited_agent_token: bool) -> Option<&'static str> {
    let spawned = is_spawned(inherited_agent_token, |name| std::env::var_os(name));
    refusal_with(operation, spawned, account_home)
}

/// Whether this CLI, still in its original environment, runs inside a spawned seat.
pub fn caller_is_spawned() -> bool {
    is_spawned(false, |name| std::env::var_os(name))
}

/// Checks admission for an unmarked test caller against a fixture-owned account home.
#[cfg(feature = "activation-test-support")]
pub fn refusal_for_test(
    operation: &str,
    fixture_account_home: &std::path::Path,
) -> Option<&'static str> {
    refusal_with(operation, false, || {
        Some(fixture_account_home.to_path_buf())
    })
}

fn is_spawned(inherited_agent_token: bool, read: impl Fn(&str) -> Option<OsString>) -> bool {
    inherited_agent_token
        || SPAWN_MARKERS
            .into_iter()
            .any(|name| read(name).is_some_and(|value| !value.to_string_lossy().trim().is_empty()))
}

fn refusal_with(
    operation: &str,
    spawned: bool,
    account_home: impl FnOnce() -> Option<PathBuf>,
) -> Option<&'static str> {
    if spawned {
        return Some(match operation {
            "restart" => concat!(
                "spawned_agent_refused: a spawned seat's restart ",
                "is decided by the daemon route, not locally"
            ),
            "cutover" => concat!(
                "spawned_agent_refused: spawned agents may not cut over the daemon; ",
                "activation follows the configured owner"
            ),
            "hold clear" => concat!(
                "spawned_agent_refused: spawned agents may not clear the generation hold ",
                "or a landing freeze; the operator clears them"
            ),
            _ => concat!(
                "spawned_agent_refused: spawned agents may not stop or start the daemon; ",
                "activation follows the configured owner"
            ),
        });
    }

    // Opening the account's bootstrap is the credential check. Its contents are
    // interpreted later, so a malformed file still proves operator access.
    if account_home().is_some_and(|home| {
        let bootstrap = home.join(".gobby").join("bootstrap.yaml");
        bootstrap.is_file() && File::open(bootstrap).is_ok()
    }) {
        return None;
    }

    Some(match operation {
        "hold clear" => concat!(
            "spawned_agent_refused: no spawn marker and no readable operator credential; ",
            "the operator clears the generation hold and landing freeze"
        ),
        _ => concat!(
            "spawned_agent_refused: no spawn marker and no readable operator credential; ",
            "daemon activation follows the configured owner"
        ),
    })
}

/// The account's home from the system's records. The environment, which any process can set, is
/// not asked.
#[cfg(unix)]
pub fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;

    crate::files_home::export_unix::account_home(None)
        .map(|home| PathBuf::from(OsString::from_vec(home)))
}

/// The account's home from the system's records.
#[cfg(windows)]
pub fn account_home() -> Option<PathBuf> {
    // On Windows dirs uses the known-folder API for the account's profile.
    dirs::home_dir()
}

/// No system record is known here.
#[cfg(not(any(unix, windows)))]
pub fn account_home() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests;
