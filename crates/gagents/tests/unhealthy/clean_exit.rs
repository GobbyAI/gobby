//! Dead terminals whose run the session-end completion may own.

use super::*;

/// Seed one run with a dead terminal that the port answers with `death`.
async fn dead(world: &World<'_>, n: u128, death: Death) -> Uuid {
    let run = world.run(n, healthy()).await;
    world.terminal(run, Pane::new(Presence::Gone)).await;
    world.dies(run, death);
    run
}

#[test]
fn a_run_its_completion_settles_counts_as_ended_and_keeps_that_ending() {
    fixture(async |world| {
        let run = dead(world, 1, Death::Completes).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![run]);
        assert_eq!(world.asked(), vec![(run, false)]);
        let stored = world.stored(run).await;
        assert_eq!((stored.status.as_str(), stored.error), ("success", None));
    });
}

#[test]
fn a_completion_that_leaves_the_run_active_has_one_more_pass_to_settle() {
    fixture(async |world| {
        let run = dead(world, 1, Death::Stalls).await;
        let mut sweep = UnhealthySweep::default();

        let first = world.pass(&mut sweep).await;
        let between = world.stored(run).await;
        let second = world.pass(&mut sweep).await;

        assert!(first.ended.is_empty());
        assert_eq!((between.status.as_str(), between.action), ("running", None));
        assert_eq!(second.ended, vec![run]);
        assert_eq!(world.asked(), vec![(run, false), (run, true)]);
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.error),
            ("error", ended_for(UNSETTLED))
        );
    });
}

#[test]
fn a_last_turn_that_did_not_complete_ends_the_run_with_the_ports_reason() {
    fixture(async |world| {
        let reason = "agent exited after its last turn ended without completing (interrupted)";
        let run = dead(world, 1, Death::Ended(reason)).await;

        let pass = world.pass(&mut UnhealthySweep::default()).await;

        assert_eq!(pass.ended, vec![run]);
        let stored = world.stored(run).await;
        assert_eq!(
            (stored.status.as_str(), stored.error),
            ("error", ended_for(reason))
        );
    });
}
