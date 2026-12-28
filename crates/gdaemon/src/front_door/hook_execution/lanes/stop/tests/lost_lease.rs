//! A provider resume whose lease is lost while its row is written: the worker is asked for no wake.

use gobby_core::write_fence::WriteFence;

use super::*;
use crate::lifecycle::worker_ops::tests::call_blocked_on;

const DEPLOYMENT: &str = "stoplanefixture1";
const ARMED: &str = "INSERT INTO deployment_runtime
    (deployment_token, fencing_epoch, grant_signing_secret)
    VALUES ('stoplanefixture1', 1, 'fixture')";

/// The lease is lost, and the pool then revoked, after the resume starts and before its wake.
#[test]
fn a_resume_asks_for_no_wake_after_the_lease_is_lost() -> anyhow::Result<()> {
    for lost in [false, true] {
        run(ARMED, async |fixture| {
            let fence = WriteFence::new(DEPLOYMENT, 1);
            fixture.pool().rebind_fence(fence.clone());
            let rig = rig([submitted(), complete(json!({"delivered": true}))]);
            let stop = fixture.stop(&rig)?;
            let attempt = fixture.fail_turn(2).await?;

            let lose = || {
                if lost {
                    fence.mark_lost();
                    fixture.pool().revoke_fence();
                }
            };
            let resume = stop.wake_provider_recovery(attempt, "server_error", PROMPT);
            let outcome =
                call_blocked_on(fixture.pool(), "inter_session_messages", lose, resume).await??;

            assert_eq!(fixture.queued().await?, ["provider-error:8:2"]);
            if lost {
                assert!(
                    rig.worker.frames().is_empty(),
                    "a lost lease asked for a wake"
                );
                assert_eq!(outcome, WakeOutcome::Failed);
            } else {
                assert_eq!(rig.worker.frames(), one_wake());
                assert_eq!(outcome, WakeOutcome::Delivered);
            }
            Ok(())
        })?;
    }
    Ok(())
}
