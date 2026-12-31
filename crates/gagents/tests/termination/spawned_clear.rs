//! A spawned session's clear records its run's existing cancel intent once, under a fresh
//! check of the cleared session; any other session schedules nothing
//! (`src/gobby/hooks/event_handlers/clear_identity.py:18-64`).

use gobby_agents::spawned_clear::{
    ClearedSession, SpawnedClear, SpawnedClearUnavailable, schedule_spawned_clear,
};

use super::*;

const MACHINE: Uuid = Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0001);
const PROJECT: Uuid = Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0001);
const ENDED_RUN: Uuid = Uuid::from_u128(402);
const OTHER_RUN: Uuid = Uuid::from_u128(403);
const DEPTH_ONLY: Uuid = Uuid::from_u128(901);
const SPAWNER_ONLY: Uuid = Uuid::from_u128(902);
const EMPTY_SPAWNER: Uuid = Uuid::from_u128(903);
const INTENT: &str = "SELECT jsonb_build_object(
       'action', pending_terminal_action,
       'reason', pending_terminal_reason,
       'requested', termination_requested_at IS NOT NULL,
       'status', status,
       'result', result)::text
     FROM agent_runs WHERE id = $1";

fn external(run_id: Uuid) -> String {
    format!("ended-run-{run_id}")
}

/// The run's session exactly as `Fixture::seed_run` stored it.
fn cleared(id: Uuid, external_id: &str) -> ClearedSession<'_> {
    ClearedSession {
        id,
        machine_id: MACHINE,
        project_id: PROJECT,
        source: "codex",
        external_id,
        session_type: "terminal",
        status: Some("active"),
    }
}

/// Seeds a session bound to no run, with the given spawn markers.
fn seed_unbound(fixture: &Fixture, id: Uuid, depth: i32, spawner: Option<&str>) {
    let mut client =
        connect_readwrite_without_grant(fixture.database.url()).expect("seed connection");
    client
        .execute(
            "INSERT INTO sessions
               (id, external_id, machine_id, source, project_id, seq_num, status, agent_depth,
                spawned_by_agent_id)
             VALUES ($1, $2, $3, 'codex', $4, $5, 'active', $6, $7)",
            &[
                &id,
                &format!("spawned-clear-{id}"),
                &MACHINE,
                &PROJECT,
                &i32::try_from(id.as_u128()).expect("small seq"),
                &depth,
                &spawner,
            ],
        )
        .expect("seed unbound session");
}

async fn intent(pool: &Pool, run_id: Uuid) -> Value {
    let row: String = pool
        .read_snapshot(async |tx| -> Result<_, TransactionError> {
            Ok(tx.query_one(INTENT, &[&run_id]).await?.get(0))
        })
        .await
        .expect("read run intent");
    serde_json::from_str(&row).expect("decode run intent")
}

fn untouched(status: &str) -> Value {
    json!({
        "action": null,
        "reason": null,
        "requested": false,
        "status": status,
        "result": STORED_RESULT,
    })
}

#[test]
fn an_unchanged_spawned_session_records_one_cancel_intent() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let session_external = external(RUN);
    let (outcome, stored) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear");
        let outcome = schedule_spawned_clear(&pool, &cleared(session_for(RUN), &session_external))
            .await
            .map_err(|error| error.to_string());
        (outcome, intent(&pool, RUN).await)
    });
    fixture.teardown();

    assert_eq!(outcome, Ok(SpawnedClear::Scheduled { run_id: RUN }));
    assert_eq!(
        stored,
        json!({
            "action": "cancel",
            "reason": "user_cancelled",
            "requested": true,
            "status": "running",
            "result": STORED_RESULT,
        }),
        "only the intent is recorded; the retry owner cancels the run"
    );
}

/// The recorded cancel is for the attempt whose session was cleared.
#[test]
fn a_retry_of_a_recorded_clear_leaves_a_replacement() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_terminal(RUN, "live");
    let session_external = external(RUN);
    let outcome = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear");
        schedule_spawned_clear(&pool, &cleared(session_for(RUN), &session_external))
            .await
            .map_err(|error| error.to_string())
    });
    assert_eq!(outcome, Ok(SpawnedClear::Scheduled { run_id: RUN }));
    assert_a_retry_leaves_a_replacement(&fixture, TerminalAction::Cancel);
    fixture.teardown();
}

/// A clear recorded before the run had a terminal is for the first one a retry finds, and stays
/// with that one when the retry is cut short.
#[test]
fn a_clear_recorded_before_any_terminal_is_kept_for_the_first_one() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let session_external = external(RUN);
    let outcome = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear");
        schedule_spawned_clear(&pool, &cleared(session_for(RUN), &session_external))
            .await
            .map_err(|error| error.to_string())
    });
    assert_eq!(outcome, Ok(SpawnedClear::Scheduled { run_id: RUN }));
    fixture.seed_terminal(RUN, "live");
    let stuck = FakeTerminal {
        stop: StopReply::Fails,
        ..FakeTerminal::live()
    };
    let selected = candidates(&fixture, 10);
    let (first, _) = retry(&fixture, &stuck, &selected[0], [0, 0], false);
    assert!(matches!(first, Err(StopFailure::Stop(_))), "{first:?}");
    assert_eq!(stuck.effects().last(), Some(&"stop"));
    assert_a_retry_leaves_a_replacement(&fixture, TerminalAction::Cancel);
    fixture.teardown();
}

/// A terminal that is not proven to be the run's own is never the first one: the retry asks and
/// ends nothing, and the intent waits for the run's own terminal.
#[test]
fn a_clear_is_not_carried_out_on_a_terminal_of_another_owner() {
    let other = Uuid::from_u128(999);
    let terminal_row = terminal_for(RUN);
    for (wrong, own) in [
        (
            "agent_run_id = NULL".to_owned(),
            format!("agent_run_id = '{RUN}'"),
        ),
        (
            format!("agent_run_id = '{OTHER_RUN}'"),
            format!("agent_run_id = '{RUN}'"),
        ),
        (
            format!("machine_id = '{other}'"),
            format!("machine_id = '{MACHINE}'"),
        ),
    ] {
        let fixture = Fixture::new();
        fixture.seed_run(RUN, "running", None);
        fixture.seed_run(OTHER_RUN, "running", None);
        fixture.change_binding(&format!(
            "INSERT INTO machines (id, hostname, owner_user_id)
             SELECT '{other}', 'spawned-clear-other', owner_user_id FROM machines
             WHERE id = '{MACHINE}'"
        ));
        let session_external = external(RUN);
        let outcome = runtime().block_on(async {
            let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear");
            schedule_spawned_clear(&pool, &cleared(session_for(RUN), &session_external))
                .await
                .map_err(|error| error.to_string())
        });
        assert_eq!(outcome, Ok(SpawnedClear::Scheduled { run_id: RUN }));
        fixture.seed_terminal(RUN, "live");
        let set = |assignment: &str| {
            fixture.change_binding(&format!(
                "UPDATE terminals SET {assignment} WHERE id = '{terminal_row}'"
            ));
        };
        set(&wrong);
        let before = stored_run(&fixture, RUN);
        let terminal = FakeTerminal::live();
        let selected = candidates(&fixture, 10);
        let (refused, deliveries) = retry(&fixture, &terminal, &selected[0], [0, 0], false);
        assert_done(&refused, &None);
        assert!(
            terminal.calls().is_empty(),
            "{wrong}: {:?}",
            terminal.calls()
        );
        assert!(deliveries.is_empty(), "{wrong}: {deliveries:?}");
        assert_eq!(stored_run(&fixture, RUN), before, "{wrong}");

        set(&own);
        let (ended, _) = retry(&fixture, &terminal, &selected[0], [0, 0], false);
        assert!(
            matches!(&ended, Ok(Some(ended)) if ended.ended_here),
            "{wrong}: {ended:?}"
        );
        fixture.teardown();
    }
}

#[test]
fn a_changed_or_missing_session_schedules_nothing() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    let session_external = external(RUN);
    let admitted = cleared(session_for(RUN), &session_external);
    let other = Uuid::from_u128(999);
    let changed = [
        ClearedSession {
            status: Some("paused"),
            ..admitted
        },
        ClearedSession {
            status: None,
            ..admitted
        },
        ClearedSession {
            external_id: "another-external",
            ..admitted
        },
        ClearedSession {
            project_id: other,
            ..admitted
        },
        ClearedSession {
            machine_id: other,
            ..admitted
        },
        ClearedSession {
            source: "claude",
            ..admitted
        },
        ClearedSession {
            session_type: "web_chat",
            ..admitted
        },
    ];
    let (outcomes, missing, stored) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear-changed");
        let mut outcomes = Vec::new();
        for session in &changed {
            outcomes.push(schedule_spawned_clear(&pool, session).await);
        }
        let missing = schedule_spawned_clear(
            &pool,
            &ClearedSession {
                id: other,
                ..admitted
            },
        )
        .await;
        (outcomes, missing, intent(&pool, RUN).await)
    });
    fixture.teardown();

    for (session, outcome) in changed.iter().zip(&outcomes) {
        assert!(
            matches!(outcome, Err(SpawnedClearUnavailable::SessionChanged)),
            "{session:?}: {outcome:?}"
        );
    }
    assert!(
        matches!(missing, Err(SpawnedClearUnavailable::SessionMissing)),
        "{missing:?}"
    );
    assert_eq!(stored, untouched("running"));
}

#[test]
fn an_unmanaged_session_is_kept() {
    let fixture = Fixture::new();
    seed_unbound(&fixture, EMPTY_SPAWNER, 0, Some(""));
    let empty_external = format!("spawned-clear-{EMPTY_SPAWNER}");
    let outcomes = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear-unmanaged");
        [
            schedule_spawned_clear(&pool, &cleared(PARENT, "ended-run-parent")).await,
            schedule_spawned_clear(&pool, &cleared(EMPTY_SPAWNER, &empty_external)).await,
        ]
        .map(|outcome| outcome.map_err(|error| error.to_string()))
    });
    fixture.teardown();

    assert_eq!(
        outcomes,
        [Ok(SpawnedClear::Unmanaged), Ok(SpawnedClear::Unmanaged)]
    );
}

#[test]
fn a_spawned_session_without_a_run_is_unavailable() {
    let fixture = Fixture::new();
    seed_unbound(&fixture, DEPTH_ONLY, 1, None);
    seed_unbound(&fixture, SPAWNER_ONLY, 0, Some("synthetic-spawner"));
    let externals = [DEPTH_ONLY, SPAWNER_ONLY].map(|id| format!("spawned-clear-{id}"));
    let outcomes = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear-unbound");
        let mut outcomes = Vec::new();
        for (id, external_id) in [DEPTH_ONLY, SPAWNER_ONLY].iter().zip(&externals) {
            outcomes.push(schedule_spawned_clear(&pool, &cleared(*id, external_id)).await);
        }
        outcomes
    });
    fixture.teardown();

    for outcome in outcomes {
        assert!(
            matches!(outcome, Err(SpawnedClearUnavailable::SpawnedWithoutRun)),
            "{outcome:?}"
        );
    }
}

#[test]
fn an_ended_run_is_left_as_it_is() {
    let fixture = Fixture::new();
    fixture.seed_run(ENDED_RUN, "success", None);
    let session_external = external(ENDED_RUN);
    let (outcome, stored) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear-ended");
        let outcome =
            schedule_spawned_clear(&pool, &cleared(session_for(ENDED_RUN), &session_external))
                .await
                .map_err(|error| error.to_string());
        (outcome, intent(&pool, ENDED_RUN).await)
    });
    fixture.teardown();

    assert_eq!(
        outcome,
        Ok(SpawnedClear::RunNotActive {
            run_id: ENDED_RUN,
            status: RunStatus::Success,
        })
    );
    assert_eq!(stored, untouched("success"));
}

#[test]
fn a_run_bound_to_another_session_is_left_as_it_is() {
    let fixture = Fixture::new();
    fixture.seed_run(RUN, "running", None);
    fixture.seed_run(OTHER_RUN, "running", None);
    fixture.change_binding(&format!(
        "UPDATE agent_runs SET child_session_id = '{}' WHERE id = '{RUN}'",
        session_for(OTHER_RUN)
    ));
    let session_external = external(RUN);
    let (outcome, stored) = runtime().block_on(async {
        let pool = fixture.armed_pool("gobby-gdaemon-spawned-clear-moved");
        let outcome = schedule_spawned_clear(&pool, &cleared(session_for(RUN), &session_external))
            .await
            .map_err(|error| error.to_string());
        (outcome, intent(&pool, RUN).await)
    });
    fixture.teardown();

    assert_eq!(outcome, Ok(SpawnedClear::RunMissing { run_id: RUN }));
    assert_eq!(stored, untouched("running"));
}
