//! The stored steps of reaping a parked run. Python's rows are in
//! `tests/storage/test_agent_resume.py` and `tests/agents/test_lifecycle_monitor.py`.

use std::sync::Arc;

use gobby_agents::runs::relaunch::reap::{Orphan, claim, finish, orphans, request};
use gobby_sessions::mutate::StatusSink;

use super::*;

const CONSUMED: &str = "daemon_stop_resume_consumed_at";
const REQUESTED: &str = "daemon_stop_orphan_reap_requested_at";
const STARTED: &str = "daemon_stop_orphan_reap_started_at";
const REAPED: &str = "daemon_stop_orphan_reaped_at";
const AT: &str = "2026-01-01T00:00:00+00:00";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn sink() -> StatusSink {
    Arc::new(|_| {})
}

/// Scene `n`, which ended `hours` ago.
async fn ended(world: &World, n: u128, hours: u32, metadata: &Value) -> Relaunch {
    let scene = world.parked(n, metadata).await;
    world
        .sql(&format!(
            "UPDATE agent_runs SET completed_at = now() - interval '{hours} hours'
             WHERE id = '{}';",
            scene.original
        ))
        .await;
    scene
}

/// The session's owner becomes a run that is not `scene`'s original.
async fn taken_over(world: &World, n: u128) -> Relaunch {
    world.resumed(n, &json!({}), "running", "prepared").await
}

async fn listed(world: &World, limit: i64) -> Vec<Uuid> {
    orphans(&world.pool, MACHINE, DAY, limit)
        .await
        .expect("orphans")
        .into_iter()
        .map(|orphan| orphan.run)
        .collect()
}

#[test]
fn a_parked_run_is_an_orphan_once_its_window_is_over_or_its_reap_is_requested() {
    fixture(async |world| {
        let old = ended(world, 1, 30, &json!({})).await;
        let oldest = ended(world, 2, 40, &json!({})).await;
        let requested = ended(world, 3, 1, &json!({REQUESTED: AT})).await;
        // An interrupted reap goes on.
        let started = ended(world, 4, 35, &json!({STARTED: AT})).await;
        ended(world, 5, 1, &json!({})).await;
        ended(world, 6, 30, &json!({CONSUMED: AT})).await;
        ended(world, 7, 30, &json!({REAPED: AT, REQUESTED: AT})).await;
        let elsewhere = ended(world, 8, 30, &json!({})).await;
        let other = taken_over(world, 9).await;
        let finished = ended(world, 10, 30, &json!({})).await;
        world
            .sql(&format!(
                "INSERT INTO machines (id, hostname, owner_user_id)
                   VALUES ('{NOBODY}', 'elsewhere', '50000000-0000-0000-0000-000000000001')
                   ON CONFLICT DO NOTHING;
                 UPDATE agent_runs SET machine_id = '{NOBODY}' WHERE id = '{}';
                 UPDATE agent_runs SET completed_at = now() - interval '30 hours'
                   WHERE id = '{}';
                 UPDATE agent_runs SET terminal_reason = 'user_cancelled' WHERE id = '{}';
                 UPDATE agent_runs SET error = 'gone' WHERE id = '{}';",
                elsewhere.original, other.original, finished.original, old.original
            ))
            .await;
        let expected = [oldest, started, old, requested].map(|scene| scene.original);
        assert_eq!(listed(world, 100).await, expected);
        assert_eq!(listed(world, 2).await, expected[..2]);

        let all = orphans(&world.pool, MACHINE, DAY, 100).await;
        let all = all.expect("orphans");
        assert_eq!(
            all[2],
            Orphan {
                run: old.original,
                child_session: old.child_session,
                error: Some("gone".into()),
            }
        );
        assert_eq!(all[0].error, None);
    });
}

#[test]
fn a_parked_run_without_an_end_ages_from_its_last_change() {
    fixture(async |world| {
        let ages = [("50 hours", true), ("1 hour", false)];
        let mut expected = Vec::new();
        for (n, (age, orphan)) in (1..).zip(ages) {
            let scene = world.parked(n, &json!({})).await;
            world
                .sql(&format!(
                    "UPDATE agent_runs SET completed_at = NULL, updated_at = now() - interval '{age}'
                     WHERE id = '{}';",
                    scene.original
                ))
                .await;
            if orphan {
                expected.push(scene.original);
            }
        }
        assert_eq!(listed(world, 100).await, expected);
    });
}

#[test]
fn a_reap_is_requested_only_for_a_run_that_is_still_parked() {
    fixture(async |world| {
        let scene = world.parked(1, &json!({"kept": 1})).await;
        let answer = request(&world.pool, scene.original).await;
        assert!(matches!(answer, Ok(true)), "{answer:?}");
        let metadata = world.metadata(scene.original).await;
        assert_eq!(metadata["kept"], 1);
        assert!(metadata[REQUESTED].is_string(), "{metadata}");

        let consumed = world.parked(2, &json!({CONSUMED: AT})).await;
        let reaped = world.parked(3, &json!({REAPED: AT})).await;
        let running = taken_over(world, 4).await;
        let before = world.stored().await;
        for run in [
            consumed.original,
            reaped.original,
            running.successor,
            NOBODY,
        ] {
            let answer = request(&world.pool, run).await;
            assert!(matches!(answer, Ok(false)), "{run}: {answer:?}");
        }
        assert_eq!(world.stored().await, before);
    });
}

#[test]
fn a_claim_fences_the_run_and_keeps_its_first_start() {
    fixture(async |world| {
        let scene = world.parked(1, &json!({"kept": 1})).await;
        let claimed = claim(&world.pool, scene.original, scene.child_session).await;
        assert!(matches!(claimed, Ok(true)), "{claimed:?}");
        let first = world.metadata(scene.original).await;
        assert_eq!(first["kept"], 1);
        assert!(first[STARTED].is_string(), "{first}");
        // The claim is what refuses a relaunch from here on.
        let refused = refuse(&world.pool, scene.original, scene.child_session, "gone").await;
        assert!(matches!(refused, Ok(false)), "{refused:?}");

        let again = claim(&world.pool, scene.original, scene.child_session).await;
        assert!(matches!(again, Ok(true)), "{again:?}");
        assert_eq!(world.metadata(scene.original).await, first);
    });
}

#[test]
fn a_run_that_moved_on_is_not_claimed() {
    fixture(async |world| {
        let consumed = world.parked(1, &json!({CONSUMED: AT})).await;
        let reaped = world.parked(2, &json!({REAPED: AT})).await;
        let resumed = taken_over(world, 3).await;
        let parked = world.parked(4, &json!({})).await;
        let before = world.stored().await;
        for (case, run, session) in [
            ("consumed", consumed.original, consumed.child_session),
            ("reaped", reaped.original, reaped.child_session),
            ("taken over", resumed.original, resumed.child_session),
            ("not parked", resumed.successor, resumed.child_session),
            ("another session", parked.original, resumed.child_session),
            ("no run", NOBODY, parked.child_session),
        ] {
            let answer = claim(&world.pool, run, session).await;
            assert!(matches!(answer, Ok(false)), "{case}: {answer:?}");
        }
        assert_eq!(world.stored().await, before);
    });
}

#[test]
fn finishing_expires_the_session_the_run_still_owns() {
    fixture(async |world| {
        let owned = world.parked(1, &json!({STARTED: AT})).await;
        let taken = taken_over(world, 2).await;
        world.patch(taken.original, &json!({STARTED: AT})).await;
        let session = world.session(taken.child_session).await;
        for scene in [owned, taken] {
            let done = finish(&world.pool, scene.original, scene.child_session, &sink()).await;
            assert!(done.is_ok(), "{done:?}");
            let metadata = world.metadata(scene.original).await;
            assert!(metadata[REAPED].is_string(), "{metadata}");
            assert_eq!(metadata[STARTED], AT);
        }
        assert_eq!(world.session(owned.child_session).await[0], "expired");
        assert_eq!(world.session(taken.child_session).await, session);
        assert_eq!(listed(world, 100).await, Vec::<Uuid>::new());
    });
}

/// Python's daemon takes the same key, so a relaunch and a reap never both take one run.
#[test]
fn every_step_waits_for_the_run_s_resume_key() {
    fixture(async |world| {
        let requested = world.parked(1, &json!({})).await;
        let claimed = world.parked(2, &json!({})).await;
        let finished = world.parked(3, &json!({STARTED: AT})).await;
        let key = |scene: Relaunch| format!("hashtext('daemon-resume:{}')", scene.original);
        let consume = |scene: Relaunch| {
            format!(
                "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                   || '{{\"{CONSUMED}\": \"{AT}\"}}'::jsonb WHERE id = '{}';",
                scene.original
            )
        };
        let pool = &world.pool;
        // What the holder did is what the step then sees.
        let step = request(pool, requested.original);
        let (waited, answer) = behind(world, &key(requested), &consume(requested), step).await;
        assert!(waited && matches!(answer, Ok(false)), "request: {answer:?}");
        let step = claim(pool, claimed.original, claimed.child_session);
        let (waited, answer) = behind(world, &key(claimed), &consume(claimed), step).await;
        assert!(waited && matches!(answer, Ok(false)), "claim: {answer:?}");
        let sessions = sink();
        let step = finish(pool, finished.original, finished.child_session, &sessions);
        let (waited, answer) = behind(world, &key(finished), "", step).await;
        assert!(waited && answer.is_ok(), "finish: {answer:?}");
    });
}

#[test]
fn no_step_writes_without_the_write_fence() {
    fixture(async |world| {
        let parked = world.parked(1, &json!({})).await;
        let started = world.parked(2, &json!({STARTED: AT})).await;
        let before = world.stored().await;
        let unarmed = pool(&world.url);
        let errors = [
            request(&unarmed, parked.original).await.err(),
            claim(&unarmed, parked.original, parked.child_session)
                .await
                .err(),
            finish(&unarmed, started.original, started.child_session, &sink())
                .await
                .err(),
        ];
        for (step, error) in ["request", "claim", "finish"].iter().zip(errors) {
            assert!(
                matches!(
                    error,
                    Some(RelaunchError::Read(RunReadError::Transaction(
                        TransactionError::Unfenced
                    )))
                ),
                "{step}: {error:?}"
            );
        }
        assert_eq!(world.stored().await, before);
    });
}
