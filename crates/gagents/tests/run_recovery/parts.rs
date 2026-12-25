//! The three parts of one pass, and the write fence.

use std::sync::Mutex as StdMutex;

use super::*;

async fn expiry_run(world: &World<'_>) -> Uuid {
    world
        .run(
            1,
            Seed {
                claimed: false,
                terminal: None,
                session_status: "active",
                ..ended()
            },
        )
        .await
}

async fn expiry_sibling(world: &World<'_>, run: Uuid, offset: u128) -> Uuid {
    let sibling = Uuid::from_u128(child_of(run).as_u128() + offset);
    execute(
        world.pool,
        &format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                                   seq_num, status, agent_run_id)
             VALUES ('{sibling}', '{sibling}', '{MACHINE}', 'codex', '{PROJECT}',
                     {}, 'waiting', '{run}')",
            900 + offset
        ),
    )
    .await;
    sibling
}

async fn expiry_pass(
    world: &World<'_>,
    sessions: gobby_sessions::mutate::StatusSink,
) -> PassOutcome {
    RunRecovery::default()
        .pass(&Pass {
            pool: world.pool,
            sessions,
            machine_id: MACHINE,
            ports: world,
            held_terminals: &[],
            host_budget: HOST_BUDGET,
        })
        .await
}

fn after_first_expiry(
    world: &World<'_>,
    first: Uuid,
    statement: String,
) -> gobby_sessions::mutate::StatusSink {
    let url = world.url.to_owned();
    Arc::new(move |effects| {
        if effects.session_id == first {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        connect_readwrite_without_grant(&url)
                            .expect("rival fixture connection")
                            .batch_execute(&statement)
                            .expect("mutate between expiry commits");
                    })
                    .join()
                    .expect("rival fixture thread");
            });
        }
    })
}

#[test]
fn expiry_row_failure_keeps_other_sessions_of_the_same_run_committed() {
    fixture(async |world| {
        let run = expiry_run(world).await;
        let first = child_of(run);
        let refused = expiry_sibling(world, run, 1).await;
        let later = expiry_sibling(world, run, 2).await;
        world.fault(&format!(
            "CREATE FUNCTION refuse_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'synthetic expiry failure'; END $$;
             CREATE TRIGGER refuse_expiry BEFORE UPDATE ON sessions FOR EACH ROW
             WHEN (OLD.id = '{refused}' AND NEW.status = 'expired')
             EXECUTE FUNCTION refuse_expiry()"
        ));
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
        let outcome = expiry_pass(world, sink).await;
        assert_eq!(
            world.session_status(first).await,
            "expired",
            "earlier commit"
        );
        assert_eq!(
            world.session_status(refused).await,
            "waiting",
            "failed commit"
        );
        assert_eq!(world.session_status(later).await, "expired", "later commit");
        assert_eq!(outcome.expired, 2, "only successful transactions count");
        assert!(outcome.error.is_some(), "failure surfaced: {outcome:?}");
        assert_eq!(*published.lock().expect("published"), vec![first, later]);
    });
}

#[test]
fn expiry_stops_after_losing_the_write_fence_between_sessions() {
    fixture(async |world| {
        let run = expiry_run(world).await;
        let first = child_of(run);
        let later = expiry_sibling(world, run, 1).await;
        let sink = after_first_expiry(
            world,
            first,
            "UPDATE deployment_runtime SET fencing_epoch = 2".to_owned(),
        );
        let outcome = expiry_pass(world, sink).await;
        assert_eq!(
            world.session_status(first).await,
            "expired",
            "earlier commit"
        );
        assert_eq!(
            world.session_status(later).await,
            "waiting",
            "lost authority"
        );
        assert_eq!(outcome.expired, 1);
        assert!(outcome.error.is_some(), "fence loss surfaced: {outcome:?}");
    });
}

#[test]
fn expiry_leaves_a_session_revived_after_selection_live() {
    fixture(async |world| {
        let run = expiry_run(world).await;
        let first = child_of(run);
        let revived = expiry_sibling(world, run, 1).await;
        let sink = after_first_expiry(
            world,
            first,
            format!(
                "UPDATE sessions SET status = 'active', updated_at = now()
                 WHERE id = '{revived}' AND status = 'waiting'"
            ),
        );
        let outcome = expiry_pass(world, sink).await;
        assert_eq!(
            world.session_status(first).await,
            "expired",
            "earlier commit"
        );
        assert_eq!(
            world.session_status(revived).await,
            "active",
            "rival revival"
        );
        assert_eq!(outcome.expired, 1);
        assert!(
            outcome.error.is_none(),
            "revival is a benign race: {outcome:?}"
        );
    });
}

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
