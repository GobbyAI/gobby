//! Dormant issuer for one prepared native AGY chat launch.

use gobby_chat::hosts::launch::{
    AGY_LAUNCH_NONCE_ENV, AgyHookProof, PreparedAgyProbe, ProbeError, issue_agy_hook_proof,
};
use gobby_core::child::ProviderEnvironment;

use crate::hold_open_interactions::binding::TIMEOUT_SECONDS;

/// The future HostPorts caller must retain the returned environment for this launch alone and
/// recheck the executable and immutable SRT config pins immediately before starting the child.
///
/// `answer_margin` is `hooks.hold_answer_margin_seconds`. The wait it gives ghook goes into the
/// environment here, because the proof covers the whole environment.
pub async fn issue_chat_proof(
    mut prepared: PreparedAgyProbe,
    answer_margin: f64,
) -> Result<(AgyHookProof, ProviderEnvironment), ProbeError> {
    with_answer_wait(&mut prepared.chat_environment, answer_margin);
    let nonce = uuid::Uuid::new_v4();
    prepared
        .chat_environment
        .insert(AGY_LAUNCH_NONCE_ENV.into(), nonce.to_string().into());
    let environment = prepared.chat_environment.clone();
    let proof = issue_agy_hook_proof(prepared).await?;
    Ok((proof, environment))
}

/// ghook's variable for the answer wait, in seconds.
const ANSWER_WAIT_ENV: &str = "GOBBY_HOOK_ANSWER_WAIT_SECONDS";
/// The largest margin: ghook refuses a wait above 600 s.
const MAX_ANSWER_MARGIN: f64 = 300.0;

/// Tells ghook how long a held tool may wait for its answer.
fn with_answer_wait(environment: &mut ProviderEnvironment, margin: f64) {
    if margin > 0.0 && margin <= MAX_ANSWER_MARGIN {
        let wait = f64::from(TIMEOUT_SECONDS) + margin;
        environment.insert(ANSWER_WAIT_ENV.into(), wait.to_string().into());
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    /// The hold lasts 300 s; ghook outwaits it by the margin. An unusable margin writes nothing,
    /// so ghook keeps its usual window.
    #[test]
    fn the_answer_wait_is_the_hold_plus_a_usable_margin() {
        for (margin, expected) in [
            (30.0, Some("330")),
            (0.5, Some("300.5")),
            (300.0, Some("600")),
            (0.0, None),
            (-1.0, None),
            (301.0, None),
            (f64::NAN, None),
        ] {
            let mut environment = ProviderEnvironment::new();
            with_answer_wait(&mut environment, margin);
            let wait: Vec<(OsString, OsString)> = environment.into_iter().collect();
            let expected: Vec<(OsString, OsString)> = expected
                .map(|wait| ("GOBBY_HOOK_ANSWER_WAIT_SECONDS".into(), wait.into()))
                .into_iter()
                .collect();
            assert_eq!(wait, expected, "margin {margin}");
        }
    }
}
