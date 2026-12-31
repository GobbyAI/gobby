//! The fail intent of a timed out run that has a process and no terminal (#27256).

use gobby_agents::init_timeout::record_uninitialized_process;

use super::stop::stored_intent;
use super::*;

const PID: i32 = 4_001;

async fn record(pool: &Pool, run: &UninitializedRun) -> bool {
    record_uninitialized_process(pool, MACHINE, INIT_TIMEOUT, run)
        .await
        .expect("record the intent")
}

/// Seeds a timed out run with `pid` and returns it as selected.
async fn seed_process(pool: &Pool, run: Uuid, pid: Option<i32>) -> UninitializedRun {
    seed(
        pool,
        run,
        Seed {
            pid,
            ..running(AGE)
        },
    )
    .await;
    seed_child(pool, run, AGE, "").await;
    selection_of(pool, run).await
}

async fn change(pool: &Pool, sql: &str, run: Uuid) {
    let client = pool.get().await.expect("change connection");
    let changed = client.execute(sql, &[&run]).await.expect("change the run");
    assert_eq!(changed, 1, "{sql}");
}

#[test]
fn a_process_without_a_terminal_gets_a_fail_intent_and_stays_active() {
    fixture(async |pool| {
        let run = seed_process(pool, run_id(1), Some(PID)).await;

        assert!(record(pool, &run).await);

        let intent = stored_intent(pool, run.id).await;
        assert_eq!(intent.0.as_deref(), Some("fail"));
        assert_eq!(intent.1.as_deref(), Some(run.error.as_str()));
        assert!(intent.2.is_some(), "the request time is stored");
        assert_eq!(status(pool, run.id).await, "running");
        assert_eq!(child_status(pool, run.id).await, "active");

        assert!(!record(pool, &run).await, "it is not written again");
        assert_eq!(stored_intent(pool, run.id).await, intent);
    });
}

/// A later pass compares the start with the run's own, so a run started again is left alone.
/// The terminal is still unknown, which a terminal the run gains later does not contradict.
#[test]
fn the_intent_names_the_start_it_is_for() {
    fixture(async |pool| {
        let run = seed_process(pool, run_id(1), Some(PID)).await;

        assert!(record(pool, &run).await);

        let client = pool.get().await.expect("read connection");
        let named: Option<bool> = client
            .query_one(
                "SELECT resume_metadata_json -> 'terminal_intent_attempt' = jsonb_build_object(
                     'requested_at', EXTRACT(EPOCH FROM termination_requested_at),
                     'started_at', EXTRACT(EPOCH FROM started_at),
                     'terminal_id', NULL,
                     'attempt_generation', NULL)
                 FROM agent_runs WHERE id = $1",
                &[&run.id],
            )
            .await
            .expect("named attempt")
            .get(0);
        assert_eq!(named, Some(true));
    });
}

#[test]
fn a_run_that_changed_after_its_selection_gets_no_intent() {
    fixture(async |pool| {
        let control = seed_process(pool, run_id(1), Some(PID)).await;
        let changes = [
            "UPDATE agent_runs SET started_at = started_at - interval '1 second' WHERE id = $1",
            "UPDATE agent_runs SET pid = 4999 WHERE id = $1",
            "UPDATE agent_runs SET child_session_id = NULL WHERE id = $1",
            "UPDATE sessions SET message_count = 1 WHERE agent_run_id = $1",
        ];
        for (n, sql) in (2..).zip(changes) {
            let run = seed_process(pool, run_id(n), Some(PID)).await;
            change(pool, sql, run.id).await;

            assert!(!record(pool, &run).await, "{sql}");
            assert_eq!(stored_intent(pool, run.id).await, (None, None, None));
        }
        assert!(record(pool, &control).await, "an unchanged run gets it");
    });
}

#[test]
fn an_intent_another_writer_stored_is_kept() {
    fixture(async |pool| {
        let control = seed_process(pool, run_id(1), Some(PID)).await;
        let run = seed_process(pool, run_id(2), Some(PID)).await;
        change(
            pool,
            "UPDATE agent_runs SET pending_terminal_action = 'cancel',
                 pending_terminal_reason = 'operator', termination_requested_at = now()
             WHERE id = $1",
            run.id,
        )
        .await;
        let before = stored_intent(pool, run.id).await;

        assert!(!record(pool, &run).await);

        assert_eq!(stored_intent(pool, run.id).await, before);
        assert!(record(pool, &control).await, "a run without one gets it");
    });
}

#[test]
fn only_a_process_without_a_terminal_gets_an_intent() {
    fixture(async |pool| {
        let control = seed_process(pool, run_id(1), Some(PID)).await;
        let cases = [
            (None, None),
            (Some(PID), Some("live")),
            (Some(PID), Some("exited")),
        ];
        for (n, (pid, terminal)) in (2..).zip(cases) {
            seed_process(pool, run_id(n), pid).await;
            if let Some(state) = terminal {
                seed_terminal(pool, run_id(n), state).await;
            }
            let run = selection_of(pool, run_id(n)).await;

            assert!(!record(pool, &run).await, "{:?}", run.exit);
            assert_eq!(stored_intent(pool, run.id).await, (None, None, None));
        }
        assert!(record(pool, &control).await, "a process alone gets it");
    });
}
