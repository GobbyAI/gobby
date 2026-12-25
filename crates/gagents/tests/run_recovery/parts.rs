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

/// An ended run whose session is still live and claims nothing, so only expire works on it.
const fn unexpired() -> Seed {
    Seed {
        claimed: false,
        terminal: None,
        session_status: "active",
        ..ended()
    }
}

/// Runs `change` in the commit of each expiry, so before the pass turns to another session.
fn on_expiry(world: &World<'_>, change: &str) {
    world.fault(&format!(
        "CREATE OR REPLACE FUNCTION on_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {change}; RETURN NULL; END $$;
         DROP TRIGGER IF EXISTS on_expiry ON sessions;
         CREATE TRIGGER on_expiry AFTER UPDATE OF status ON sessions
         FOR EACH ROW WHEN (NEW.status = 'expired') EXECUTE FUNCTION on_expiry();"
    ));
}

/// One pass of a fresh start, which adds each session it publishes to `published`.
async fn publishing(world: &World<'_>, published: &Arc<StdMutex<Vec<Uuid>>>) -> PassOutcome {
    let sink = Arc::clone(published);
    RunRecovery::default()
        .pass(&Pass {
            pool: world.pool,
            sessions: Arc::new(move |effects| {
                sink.lock().expect("published").push(effects.session_id);
            }),
            machine_id: MACHINE,
            ports: world,
            held_terminals: &[],
            host_budget: HOST_BUDGET,
        })
        .await
}

async fn statuses_of(world: &World<'_>, runs: &[Uuid]) -> Vec<String> {
    let mut found = Vec::new();
    for run in runs {
        found.push(world.session_status(child_of(*run)).await);
    }
    found
}

#[test]
fn a_lease_lost_between_two_sessions_ends_the_pass_and_is_reported() {
    fixture(async |world| {
        let mut wrong = Vec::new();
        for (n, lost) in [
            (10, "fencing_epoch = 2"),
            (20, "deployment_token = 'revoked'"),
        ] {
            let runs = [
                world.run(n + 1, unexpired()).await,
                world.run(n + 2, unexpired()).await,
                world.run(n + 3, unexpired()).await,
            ];
            on_expiry(world, &format!("UPDATE deployment_runtime SET {lost}"));
            let published = Arc::default();
            let outcome = publishing(world, &published).await;
            let sent = published.lock().expect("published").clone();
            let found = statuses_of(world, &runs).await;
            if found != ["expired", "active", "active"]
                || sent != [child_of(runs[0])]
                || outcome.expired != 1
                || outcome.error.is_none()
            {
                wrong.push((lost, found, sent.len(), outcome));
            }
            execute(
                world.pool,
                &format!(
                    "UPDATE deployment_runtime
                     SET fencing_epoch = 1, deployment_token = '{DEPLOYMENT}';
                     UPDATE sessions SET status = 'deleted' WHERE agent_run_id IS NOT NULL"
                ),
            )
            .await;
        }
        assert!(wrong.is_empty(), "after the lease was lost: {wrong:#?}");
    });
}

#[test]
fn a_session_no_longer_due_after_the_read_is_left_alone() {
    fixture(async |world| {
        let mut wrong = Vec::new();
        for (n, change, kept) in [
            (10, "UPDATE agent_runs SET status = 'running'", "active"),
            (
                20,
                "UPDATE agent_runs SET status = 'cancelled', terminal_reason = 'daemon_stop'",
                "active",
            ),
            (30, "UPDATE sessions SET status = 'deleted'", "deleted"),
            (40, "UPDATE sessions SET agent_run_id = NULL", "active"),
        ] {
            let runs = [
                world.run(n + 1, unexpired()).await,
                world.run(n + 2, unexpired()).await,
            ];
            let changed = if change.starts_with("UPDATE sessions") {
                child_of(runs[1])
            } else {
                runs[1]
            };
            on_expiry(world, &format!("{change} WHERE id = '{changed}'"));
            let published = Arc::default();
            let outcome = publishing(world, &published).await;
            let found = statuses_of(world, &runs).await;
            let sent = published.lock().expect("published").clone();
            if found != ["expired", kept]
                || sent != [child_of(runs[0])]
                || outcome.expired != 1
                || outcome.error.is_some()
            {
                wrong.push((change, found, sent.len(), outcome));
            }
        }
        assert!(wrong.is_empty(), "expired though no longer due: {wrong:#?}");
    });
}

/// The transactions at work on this database's sessions. The pool's role may not read the
/// state of other backends in `pg_stat_activity`.
const SESSION_LOCKS: &str = "SELECT 1 FROM pg_locks
     WHERE relation = 'sessions'::regclass
       AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";

/// Waits until `sql` answers true.
async fn until(world: &World<'_>, sql: &str) {
    let client = world.pool.get().await.expect("reader");
    for _ in 0..1000 {
        if client.query_one(sql, &[]).await.expect("poll").get(0) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("still false: {sql}");
}

#[test]
fn a_pass_cut_off_after_its_first_expiry_keeps_it_and_the_next_start_finishes() {
    fixture(async |world| {
        let runs = [
            world.run(1, unexpired()).await,
            world.run(2, unexpired()).await,
            world.run(3, unexpired()).await,
        ];
        let published = Arc::default();
        let rival = world.pool.get().await.expect("rival connection");
        rival
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM sessions WHERE id = '{}' FOR UPDATE",
                child_of(runs[1])
            ))
            .await
            .expect("hold the second session");
        let held = format!(
            "SELECT EXISTS ({SESSION_LOCKS} AND pid IN (SELECT pid FROM pg_locks WHERE NOT granted))"
        );
        tokio::select! {
            outcome = publishing(world, &published) => panic!("the pass was not held: {outcome:?}"),
            () = until(world, &held) => {}
        }
        rival.batch_execute("ROLLBACK").await.expect("release");
        until(world, &format!("SELECT NOT EXISTS ({SESSION_LOCKS})")).await;
        assert_eq!(
            statuses_of(world, &runs).await,
            ["expired", "active", "active"],
            "cut off at the second session"
        );
        let first = [child_of(runs[0])];
        assert_eq!(*published.lock().expect("published"), first, "sent once");
        let next = publishing(world, &published).await;
        assert_eq!(statuses_of(world, &runs).await, ["expired"; 3]);
        assert_eq!((next.expired, next.error), (2, None));
        assert_eq!(
            *published.lock().expect("published"),
            runs.map(child_of),
            "each session is sent once over both starts"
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
