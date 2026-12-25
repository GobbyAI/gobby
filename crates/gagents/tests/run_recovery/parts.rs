//! The three parts of one pass, and the write fence.

use std::sync::Mutex as StdMutex;

use super::*;

#[test]
fn r15_a_failing_close_still_lets_recover_and_expire_run_and_reports_the_error() {
    fixture(async |world| {
        let control = world.control().await;
        let lingering = world
            .run(
                1,
                Seed {
                    claimed: false,
                    ..ended()
                },
            )
            .await;
        let live = world
            .run(
                2,
                Seed {
                    claimed: false,
                    terminal: None,
                    session_status: "active",
                    ..ended()
                },
            )
            .await;
        world.fault(&format!(
            "CREATE FUNCTION refuse_close() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'synthetic close failure'; END $$;
             CREATE TRIGGER refuse_close BEFORE UPDATE ON terminals FOR EACH ROW
             WHEN (OLD.id = '{}') EXECUTE FUNCTION refuse_close()",
            terminal_of(lingering)
        ));
        let outcome = world.once().await;
        world
            .assert_recovered(control, "recover after the failed close")
            .await;
        assert_eq!(
            world.session_status(child_of(live)).await,
            "expired",
            "expire still runs"
        );
        assert!(
            outcome.error.is_some(),
            "the close failure is reported: {outcome:?}"
        );
        assert_eq!(
            world.terminal_state(lingering).await,
            "live",
            "the refused close wrote nothing"
        );
    });
}

#[test]
fn r16_expire_ends_live_sessions_of_ended_runs_and_publishes_them_but_not_a_parked_runs() {
    fixture(async |world| {
        let ended_run = world
            .run(
                1,
                Seed {
                    claimed: false,
                    terminal: None,
                    session_status: "active",
                    ..ended()
                },
            )
            .await;
        let parked = world
            .run(
                2,
                Seed {
                    status: "cancelled",
                    terminal_reason: Some("daemon_stop"),
                    claimed: false,
                    terminal: None,
                    session_status: "active",
                    ..ended()
                },
            )
            .await;
        let published = Arc::new(StdMutex::new(Vec::new()));
        let sink = {
            let published = Arc::clone(&published);
            Arc::new(move |effects: gobby_sessions::events::StatusEffects| {
                published
                    .lock()
                    .expect("published")
                    .push(effects.session_id);
            })
        };
        let outcome = RunRecovery::default()
            .pass(&Pass {
                pool: world.pool,
                sessions: sink,
                machine_id: MACHINE,
                ports: world,
                held_terminals: &[],
                host_budget: HOST_BUDGET,
            })
            .await;
        assert_eq!(
            world.session_status(child_of(ended_run)).await,
            "expired",
            "expired"
        );
        assert_eq!(outcome.expired, 1, "one session expired");
        assert_eq!(
            *published.lock().expect("published"),
            vec![child_of(ended_run)],
            "its status is published"
        );
        assert_eq!(
            world.session_status(child_of(parked)).await,
            "active",
            "parked stays live"
        );
    });
}

#[test]
fn one_session_that_cannot_expire_does_not_hold_back_the_others() {
    fixture(async |world| {
        let live = Seed {
            claimed: false,
            terminal: None,
            session_status: "active",
            ..ended()
        };
        let first = world.run(1, live).await;
        let stuck = world.run(2, live).await;
        let last = world.run(3, live).await;
        world.fault(&format!(
            "CREATE FUNCTION refuse_stuck_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'synthetic refusal'; END $$;
             CREATE TRIGGER refuse_stuck_expiry AFTER UPDATE OF status ON sessions
             FOR EACH ROW WHEN (NEW.status = 'expired' AND NEW.id = '{}')
             EXECUTE FUNCTION refuse_stuck_expiry();",
            child_of(stuck)
        ));
        let outcome = world.once().await;
        let mut found = Vec::new();
        for run in [first, stuck, last] {
            found.push(world.session_status(child_of(run)).await);
        }
        assert_eq!(found, ["expired", "active", "expired"]);
        assert_eq!(outcome.expired, 2, "both others are counted");
    });
}

#[test]
fn r18_a_raised_epoch_or_a_revoked_deployment_writes_nothing() {
    fixture(async |world| {
        let control = world
            .run(
                CONTROL,
                Seed {
                    session_status: "active",
                    ..ended()
                },
            )
            .await;
        for (fence, restore) in [
            (
                "UPDATE deployment_runtime SET fencing_epoch = 2".to_owned(),
                "UPDATE deployment_runtime SET fencing_epoch = 1".to_owned(),
            ),
            (
                "UPDATE deployment_runtime SET deployment_token = 'revoked'".to_owned(),
                format!("UPDATE deployment_runtime SET deployment_token = '{DEPLOYMENT}'"),
            ),
        ] {
            let fence = fence.as_str();
            execute(world.pool, fence).await;
            world.once().await;
            execute(world.pool, &restore).await;
            world.assert_untouched(control, fence).await;
            assert_eq!(
                world.terminal_state(control).await,
                "live",
                "{fence}: no close"
            );
            assert_eq!(
                world.session_status(child_of(control)).await,
                "active",
                "{fence}: no expiry"
            );
        }
        world.once().await;
        world
            .assert_recovered(control, "with the fence restored")
            .await;
    });
}
