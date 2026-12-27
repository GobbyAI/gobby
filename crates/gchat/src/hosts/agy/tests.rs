use std::time::Duration;

use gobby_core::acp::ChildEnvironment;

use super::prompt_idle_timeout;
use crate::hosts::launch::hook_environment_hash;

#[test]
fn agy_progress_timeout_uses_the_agy_override_and_finite_default() {
    let environment = |value: &str| {
        ChildEnvironment::from([
            ("GOBBY_ACP_PROMPT_TIMEOUT_SECONDS".into(), "900".into()),
            ("GOBBY_AGY_ACP_PROMPT_TIMEOUT_SECONDS".into(), value.into()),
        ])
    };

    assert_eq!(
        prompt_idle_timeout(Some(0.25), &environment("3")),
        Duration::from_millis(250),
        "the explicit test deadline takes precedence"
    );
    assert_eq!(
        prompt_idle_timeout(Some(f64::INFINITY), &environment("3")),
        Duration::from_secs(3),
        "an unusable explicit value falls through to the AGY environment"
    );
    assert_eq!(
        prompt_idle_timeout(None, &ChildEnvironment::new()),
        Duration::from_secs(120)
    );
    for invalid in ["0", "-1", "NaN", "inf", "1e19", "1e300", "invalid"] {
        assert_eq!(
            prompt_idle_timeout(None, &environment(invalid)),
            Duration::from_secs(120),
            "an unusable AGY timeout falls back to 120 seconds: {invalid}"
        );
    }
}

#[test]
fn agy_hook_environment_encoding_binds_field_boundaries_and_ignores_entry_order() {
    let hash = |entries: [(&str, &str); 2]| {
        hook_environment_hash(&ChildEnvironment::from(
            entries.map(|(key, value)| (key.into(), value.into())),
        ))
    };
    let ordered = hash([("ab", "c"), ("name", "value")]);
    let reversed = hash([("name", "value"), ("ab", "c")]);
    let moved_boundary = hash([("a", "bc"), ("name", "value")]);

    assert!(ordered == reversed, "entry order changed the proof binding");
    assert!(
        ordered != moved_boundary,
        "the binding failed to distinguish a different field boundary"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod launch;
