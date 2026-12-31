//! Which ended runs' claims recovery releases, and the rechecks under its locks.

use std::time::Instant;

use super::*;

/// The session that claimed the task for the run, holding the claim in its variables too.
fn claimer_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 40_000)
}

/// A second session of the run's machine, for a run to move to or a rival to claim with.
fn other_session_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 50_000)
}

/// The run's second run, for successors and sessions of two runs.
fn second_run_of(run: Uuid) -> Uuid {
    Uuid::from_u128(run.as_u128() + 60_000)
}

/// Seed a live session `session` whose variables claim `task`.
async fn session_claiming(world: &World<'_>, session: Uuid, task: Uuid, seq: i32) {
    let client = world.pool.get().await.expect("seed connection");
    client
        .execute(
            "INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, $2, $3, 'codex', $4, $5, 'active')",
            &[&session, &session.to_string(), &MACHINE, &PROJECT, &seq],
        )
        .await
        .expect("seed session");
    let variables = json!({
        "claimed_tasks": {task.to_string(): "#claimed"},
        "task_claimed": true,
        "active_task_id": task.to_string(),
    });
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&session, &variables],
        )
        .await
        .expect("seed session variables");
}

/// Name a claimer session as the run's `claimed_session_id`.
async fn with_claimer(world: &World<'_>, run: Uuid, seq: i32) -> Uuid {
    let claimer = claimer_of(run);
    session_claiming(world, claimer, task_of(run), seq).await;
    execute(
        world.pool,
        &format!("UPDATE agent_runs SET claimed_session_id = '{claimer}' WHERE id = '{run}'"),
    )
    .await;
    claimer
}

/// Seed a bare run of this machine with no session of its own.
async fn bare_run(world: &World<'_>, run: Uuid, status: &str) {
    execute(
        world.pool,
        &format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
             VALUES ('{run}', '{MACHINE}', '{PARENT}', 'fixture', '', '{status}')"
        ),
    )
    .await;
}

/// A valid `operator_claim_hold` stamped now, as SQL text.
fn hold_statement(session: Uuid) -> String {
    format!(
        "UPDATE session_variables SET variables = variables || jsonb_build_object(
            'operator_claim_hold', jsonb_build_object(
                'actor_session_id', '{PARENT}',
                'reason', 'synthetic hold',
                'created_at', to_char(now() AT TIME ZONE 'UTC',
                    'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"')))
         WHERE session_id = '{session}'"
    )
}

#[test]
fn r1_ended_runs_with_the_agent_gone_lose_claim_mutex_and_both_sessions_variables() {
    fixture(async |world| {
        let failed = world.run(1, ended()).await;
        let timed_out = world
            .run(
                2,
                Seed {
                    status: "timeout",
                    ..ended()
                },
            )
            .await;
        let cancelled = world
            .run(
                3,
                Seed {
                    status: "cancelled",
                    terminal_reason: Some("user"),
                    ..ended()
                },
            )
            .await;
        let claimer = with_claimer(world, failed, 101).await;
        world.once().await;
        world.assert_recovered(failed, "error run").await;
        world.assert_recovered(timed_out, "timeout run").await;
        world.assert_recovered(cancelled, "cancelled run").await;
        let variables = world.variables(claimer).await;
        assert_eq!(
            variables["claimed_tasks"],
            json!({}),
            "the claimer's variables are cleared"
        );
    });
}

#[test]
fn r2_a_successful_runs_claim_goes_only_once_its_session_has_ended() {
    fixture(async |world| {
        let ended_session = world
            .run(
                1,
                Seed {
                    status: "success",
                    ..ended()
                },
            )
            .await;
        let live_session = world
            .run(
                2,
                Seed {
                    status: "success",
                    session_status: "active",
                    ..ended()
                },
            )
            .await;
        world.once().await;
        world.assert_recovered(ended_session, "ended session").await;
        world.assert_untouched(live_session, "live session").await;
    });
}

#[test]
fn r5_a_parked_run_and_a_run_whose_successor_holds_its_session_are_untouched() {
    fixture(async |world| {
        let control = world.control().await;
        let parked = world
            .run(
                1,
                Seed {
                    status: "cancelled",
                    terminal_reason: Some("daemon_stop"),
                    ..ended()
                },
            )
            .await;
        let resumed = world
            .run(
                2,
                Seed {
                    status: "cancelled",
                    terminal_reason: Some("daemon_stop"),
                    ..ended()
                },
            )
            .await;
        let successor = second_run_of(resumed);
        bare_run(world, successor, "running").await;
        execute(
            world.pool,
            &format!(
                "UPDATE agent_runs SET child_session_id = '{child}' WHERE id = '{successor}';
                 UPDATE agent_runs SET resume_metadata_json = jsonb_build_object(
                     'daemon_stop_resume_consumed_by_run_id', '{successor}',
                     'daemon_stop_resume_consumed_at', '2026-12-01T00:00:00+00:00')
                 WHERE id = '{resumed}'",
                child = child_of(resumed),
            ),
        )
        .await;
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(parked, "parked run").await;
        world
            .assert_untouched(resumed, "run with a successor")
            .await;
    });
}

/// The reap of a parked run releases no claim itself, also when its session had expired before.
#[test]
fn a_parked_run_whose_reap_started_loses_its_claim() {
    fixture(async |world| {
        let reaped = world
            .run(
                1,
                Seed {
                    status: "cancelled",
                    terminal_reason: Some("daemon_stop"),
                    ..ended()
                },
            )
            .await;
        execute(
            world.pool,
            &format!(
                "UPDATE agent_runs SET resume_metadata_json = jsonb_build_object(
                     'daemon_stop_orphan_reap_started_at', '2026-12-01T00:00:00+00:00')
                 WHERE id = '{reaped}'"
            ),
        )
        .await;
        world.once().await;
        world.assert_recovered(reaped, "reaped run").await;
    });
}

#[test]
fn r6_a_child_session_bound_to_another_run_is_untouched() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, ended()).await;
        let other = second_run_of(run);
        bare_run(world, other, "running").await;
        execute(
            world.pool,
            &format!(
                "UPDATE sessions SET agent_run_id = '{other}' WHERE id = '{}'",
                child_of(run)
            ),
        )
        .await;
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "bound to another run").await;
    });
}

#[test]
fn r7_a_task_claimed_by_someone_else_after_the_read_keeps_its_new_owner() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, ended()).await;
        let rival = other_session_of(run);
        session_claiming(world, rival, task_of(run), 102).await;
        world.meanwhile(
            run,
            format!(
                "UPDATE tasks SET claimed_by_session_id = '{rival}' WHERE id = '{}'",
                task_of(run)
            ),
        );
        world.once().await;
        world.assert_recovered(control, "control").await;
        assert_eq!(
            world.owner(task_of(run)).await,
            Some(rival),
            "the new owner keeps the task"
        );
        let variables = world.variables(rival).await;
        assert_eq!(
            variables["task_claimed"],
            json!(true),
            "the new owner keeps its variables"
        );
    });
}

#[test]
fn r8_a_run_set_back_to_running_after_the_read_is_untouched() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, ended()).await;
        world.meanwhile(
            run,
            format!("UPDATE agent_runs SET status = 'running' WHERE id = '{run}'"),
        );
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "run back to running").await;
    });
}

#[test]
fn r9_the_claimer_owning_the_task_keeps_its_variables_and_the_childs_leftovers_go() {
    fixture(async |world| {
        let run = world
            .run(
                1,
                Seed {
                    status: "cancelled",
                    terminal_reason: Some("user"),
                    ..ended()
                },
            )
            .await;
        let claimer = with_claimer(world, run, 101).await;
        execute(
            world.pool,
            &format!(
                "UPDATE tasks SET claimed_by_session_id = '{claimer}' WHERE id = '{}'",
                task_of(run)
            ),
        )
        .await;
        world.once().await;
        let child = world.variables(child_of(run)).await;
        assert_eq!(
            child["claimed_tasks"],
            json!({}),
            "the child's leftover variables are cleared"
        );
        assert_eq!(
            world.owner(task_of(run)).await,
            Some(claimer),
            "the claimer keeps the task"
        );
        let variables = world.variables(claimer).await;
        assert_eq!(
            variables["task_claimed"],
            json!(true),
            "the claimer keeps its variables"
        );
    });
}

#[test]
fn r10_escalated_and_closed_tasks_are_untouched() {
    fixture(async |world| {
        let control = world.control().await;
        let escalated = world.run(1, ended()).await;
        let closed = world.run(2, ended()).await;
        execute(
            world.pool,
            &format!(
                "UPDATE tasks SET escalated_at = now(), is_escalated = TRUE WHERE id = '{}';
                 UPDATE tasks SET closed_at = now(), closed_reason = 'done' WHERE id = '{}'",
                task_of(escalated),
                task_of(closed)
            ),
        )
        .await;
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(escalated, "escalated task").await;
        world.assert_untouched(closed, "closed task").await;
    });
}

#[test]
fn r11_a_run_row_locked_elsewhere_is_skipped_at_once_and_recovered_next_pass() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, ended()).await;
        let rival = world.pool.get().await.expect("rival connection");
        rival
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM agent_runs WHERE id = '{run}' FOR UPDATE"
            ))
            .await
            .expect("rival holds the run row");
        let started = Instant::now();
        world.once().await;
        let took = started.elapsed();
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "locked run").await;
        assert!(
            took < Duration::from_millis(1_500),
            "skipped without waiting: {took:?}"
        );
        rival
            .batch_execute("ROLLBACK")
            .await
            .expect("rival lets go");
        drop(rival);
        world.once().await;
        world.assert_recovered(run, "the next pass").await;
    });
}

#[test]
fn r12_a_task_row_held_past_the_lock_timeout_is_skipped_and_the_others_are_done() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, ended()).await;
        let rival = world.pool.get().await.expect("rival connection");
        rival
            .batch_execute(&format!(
                "BEGIN; SELECT 1 FROM tasks WHERE id = '{}' FOR UPDATE",
                task_of(run)
            ))
            .await
            .expect("rival holds the task row");
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "task row held").await;
        rival
            .batch_execute("ROLLBACK")
            .await
            .expect("rival lets go");
    });
}

#[test]
fn r13_a_run_behind_more_than_a_hundred_settled_runs_is_recovered() {
    fixture(async |world| {
        for n in 1..=101 {
            world
                .run(
                    n,
                    Seed {
                        claimed: false,
                        terminal: None,
                        ..ended()
                    },
                )
                .await;
        }
        let run = world.run(500, ended()).await;
        world.once().await;
        world.assert_recovered(run, "behind 101 settled runs").await;
    });
}

#[test]
fn r19_a_second_pass_with_nothing_left_writes_nothing() {
    fixture(async |world| {
        let control = world.control().await;
        let mut recovery = RunRecovery::default();
        world.pass(&mut recovery).await;
        world.assert_recovered(control, "first pass").await;
        let stamps = "SELECT (SELECT updated_at FROM tasks WHERE id = $1)::text
                          || (SELECT updated_at FROM session_variables WHERE session_id = $2)::text
                          || (SELECT updated_at FROM sessions WHERE id = $2)::text
                          || (SELECT updated_at FROM terminals WHERE id = $3)::text";
        let read = async || -> String {
            world
                .pool
                .get()
                .await
                .expect("read connection")
                .query_one(
                    stamps,
                    &[&task_of(control), &child_of(control), &terminal_of(control)],
                )
                .await
                .expect("stamps")
                .get(0)
        };
        let before = read().await;
        let second = world.pass(&mut recovery).await;
        assert_eq!(
            second,
            PassOutcome::default(),
            "the second pass does nothing"
        );
        assert_eq!(read().await, before, "and writes nothing");
    });
}

#[test]
fn r20_a_child_session_moved_after_the_read_is_untouched() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, ended()).await;
        let moved = other_session_of(run);
        session_claiming(world, moved, Uuid::from_u128(1), 102).await;
        world.meanwhile(
            run,
            format!("UPDATE agent_runs SET child_session_id = '{moved}' WHERE id = '{run}'"),
        );
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "child moved").await;
    });
}

#[test]
fn r35r_an_operator_hold_keeps_the_claim_also_when_set_after_the_read() {
    fixture(async |world| {
        let control = world.control().await;
        let held = world
            .run(
                1,
                Seed {
                    status: "success",
                    ..ended()
                },
            )
            .await;
        let held_later = world
            .run(
                2,
                Seed {
                    status: "success",
                    ..ended()
                },
            )
            .await;
        execute(world.pool, &hold_statement(child_of(held))).await;
        world.meanwhile(held_later, hold_statement(child_of(held_later)));
        world.once().await;
        world.assert_recovered(control, "control").await;
        world
            .assert_untouched(held, "hold set before the pass")
            .await;
        world
            .assert_untouched(held_later, "hold set after the read")
            .await;
    });
}

#[test]
fn r38_a_session_put_back_on_a_run_that_carries_a_successor_mark_is_recovered() {
    fixture(async |world| {
        let run = world.run(1, ended()).await;
        let failed_resume = second_run_of(run);
        bare_run(world, failed_resume, "error").await;
        execute(
            world.pool,
            &format!(
                "UPDATE agent_runs SET resume_metadata_json = jsonb_build_object(
                     'daemon_stop_resume_consumed_by_run_id', '{failed_resume}')
                 WHERE id = '{run}'"
            ),
        )
        .await;
        world.once().await;
        world
            .assert_recovered(run, "successor holds another session")
            .await;
    });
}

#[test]
fn r39r_a_session_linked_to_its_run_only_by_agent_run_id_is_recovered() {
    fixture(async |world| {
        let run = world.run(1, ended()).await;
        execute(
            world.pool,
            &format!("UPDATE agent_runs SET child_session_id = NULL WHERE id = '{run}'"),
        )
        .await;
        world.once().await;
        world
            .assert_recovered(run, "linked by agent_run_id only")
            .await;
    });
}

#[test]
fn r40_a_session_of_two_runs_with_one_still_alive_keeps_its_claim() {
    fixture(async |world| {
        let control = world.control().await;
        let run = world.run(1, ended()).await;
        let alive = second_run_of(run);
        bare_run(world, alive, "running").await;
        execute(
            world.pool,
            &format!(
                "UPDATE agent_runs SET child_session_id = '{}' WHERE id = '{alive}'",
                child_of(run)
            ),
        )
        .await;
        world.once().await;
        world.assert_recovered(control, "control").await;
        world.assert_untouched(run, "one run still alive").await;
    });
}
