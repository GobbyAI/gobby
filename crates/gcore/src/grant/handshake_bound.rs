//! The runtime handshake bound: how long a caller with no deadline of its own waits on the
//! daemon's runtime handshake. The daemon publishes it in the runtime settings as
//! `runtime_handshake_timeout_seconds`; a missing or invalid value means the default.

use super::cache::{CachePair, inspect_cache_pair};
use super::handshake::deployment_token as derived_deployment_token;
use super::{interactive_cache_path, load_binding};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// The runtime settings key that carries the bound, in seconds.
pub const RUNTIME_HANDSHAKE_TIMEOUT_KEY: &str = "runtime_handshake_timeout_seconds";
/// The bound when the daemon publishes none, or an invalid one.
pub const DEFAULT_HANDSHAKE_BOUND: Duration = Duration::from_secs(30);
/// The largest bound accepted. The daemon stores any float, so a larger value means the default.
pub const MAX_HANDSHAKE_BOUND: Duration = Duration::from_secs(300);

/// A published bound, or `None` unless it is a finite number of seconds above zero and
/// no larger than [`MAX_HANDSHAKE_BOUND`].
pub fn parse_handshake_bound(raw: &str) -> Option<Duration> {
    let seconds: f64 = raw.trim().parse().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 || seconds > MAX_HANDSHAKE_BOUND.as_secs_f64() {
        return None;
    }
    let bound = Duration::from_secs_f64(seconds);
    (!bound.is_zero()).then_some(bound)
}

/// The bound a runtime settings map publishes, else [`DEFAULT_HANDSHAKE_BOUND`].
pub fn handshake_bound(settings: &BTreeMap<String, String>) -> Duration {
    settings
        .get(RUNTIME_HANDSHAKE_TIMEOUT_KEY)
        .and_then(|raw| parse_handshake_bound(raw))
        .unwrap_or(DEFAULT_HANDSHAKE_BOUND)
}

/// The bound in the project's cached runtime settings, read without locking or writing.
/// Only a coherent grant and settings pair counts; anything else gives the default.
pub(super) fn cached_handshake_bound(
    home: &Path,
    daemon_url: &str,
    project_id: &str,
    code_overlay_project_id: Option<&str>,
) -> Duration {
    let token = load_binding(home, daemon_url)
        .map(|binding| binding.deployment_token)
        .unwrap_or_else(|| derived_deployment_token(home));
    let path = interactive_cache_path(home, &token, project_id, code_overlay_project_id);
    match inspect_cache_pair(&path) {
        Ok(Some(CachePair::Coherent(_, settings))) => handshake_bound(&settings.settings),
        _ => DEFAULT_HANDSHAKE_BOUND,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_bound_parses_to_its_seconds() {
        assert_eq!(parse_handshake_bound("1"), Some(Duration::from_secs(1)));
        assert_eq!(
            parse_handshake_bound(" 2.5 "),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(parse_handshake_bound("300"), Some(MAX_HANDSHAKE_BOUND));
    }

    #[test]
    fn an_invalid_bound_is_refused() {
        for raw in [
            "", "0", "1e-20", "-1", "300.5", "1e9", "NaN", "inf", "-inf", "thirty", "1s",
        ] {
            assert_eq!(parse_handshake_bound(raw), None, "{raw:?} must be refused");
        }
    }

    #[test]
    fn a_missing_or_invalid_setting_falls_back_to_the_default() {
        let mut settings = BTreeMap::new();
        assert_eq!(handshake_bound(&settings), DEFAULT_HANDSHAKE_BOUND);
        settings.insert(RUNTIME_HANDSHAKE_TIMEOUT_KEY.to_string(), "0".to_string());
        assert_eq!(handshake_bound(&settings), DEFAULT_HANDSHAKE_BOUND);
        settings.insert(RUNTIME_HANDSHAKE_TIMEOUT_KEY.to_string(), "7".to_string());
        assert_eq!(handshake_bound(&settings), Duration::from_secs(7));
    }
}
