use gobby_agents::runs::RunReadError;
use gobby_agents::termination::{
    RemotePromptFailure, RemotePromptFailureOutcome, settle_remote_prompt_delivery_failure,
};
use gobby_core::postgres_pool::TransactionError;
use gobby_daemon::completion_delivery::{RevokeFailure, RevokeRun};
use gobby_daemon::node_commands::{
    CommandFrame, OkReply, ReplyFrame, ReplyResult, ReplyTag, StopExactCommand, StopExactResult,
    StopExactStatus, TrueFlag,
};
use gobby_daemon::nodes::prompt_delivery_failure::{
    replay_held_prompt_failure, replay_prompt_failure_pass,
};

use super::*;

pub(super) const EFFECT_BOUND: Duration = Duration::from_secs(20);
const COMMIT_GATE: i64 = 2_603_301;

#[derive(Clone, Copy)]
enum RevokeResponse {
    Incomplete,
    Withhold,
    SupersedeLease,
}

async fn prompt_stop_marker(pool: &Pool, run_id: Uuid) -> Result<(String, Value)> {
    let client = pool.get().await?;
    let row = client
        .query_one(
            "SELECT status, COALESCE(resume_metadata_json -> 'remote_stop', 'null'::jsonb)::text
             FROM agent_runs WHERE id = $1",
            &[&run_id],
        )
        .await?;
    Ok((row.get(0), serde_json::from_str(&row.get::<_, String>(1))?))
}

fn assert_exact_marker(marker: &Value, terminal_pending: bool) {
    assert_marker_for_epoch(marker, Some(EPOCH), terminal_pending);
}

fn assert_marker_for_epoch(marker: &Value, epoch: Option<&str>, terminal_pending: bool) {
    assert_eq!(marker["run_id"], RUN.to_string());
    assert_eq!(marker["terminal_id"], TERM.to_string());
    assert_eq!(marker["machine_id"], NODE.to_string());
    assert_eq!(marker["attempt_generation"], 1);
    assert_eq!(marker["expected_host_epoch"], json!(epoch));
    assert_eq!(marker["workspace_held"], true);
    assert_eq!(marker["prompt_failure"], true);
    assert_eq!(marker["terminal_stop_pending"], terminal_pending);
}

fn observe_revoke(fixture: &Fixture, response: RevokeResponse) -> RevokeRun {
    observe_revoke_for_epoch(fixture, response, Some(EPOCH))
}

fn observe_revoke_for_epoch(
    fixture: &Fixture,
    response: RevokeResponse,
    epoch: Option<&'static str>,
) -> RevokeRun {
    let pool = fixture.pool.clone();
    let effects = fixture.effects.0.clone();
    Arc::new(move |run_id| {
        let pool = pool.clone();
        let effects = effects.clone();
        Box::pin(async move {
            let (status, marker) = prompt_stop_marker(&pool, run_id)
                .await
                .expect("read the committed failure from the revocation callback");
            assert_eq!(status, "error");
            assert_marker_for_epoch(&marker, epoch, true);
            effects.lock().unwrap().push(Effect::Revoke(run_id));
            match response {
                RevokeResponse::Incomplete => Err(RevokeFailure::Incomplete("fixture".into())),
                RevokeResponse::Withhold => std::future::pending().await,
                RevokeResponse::SupersedeLease => {
                    pool.get()
                        .await
                        .expect("read the runtime fixture")
                        .execute(
                            "UPDATE deployment_runtime SET fencing_epoch = 2
                             WHERE deployment_token = $1",
                            &[&DEPLOYMENT],
                        )
                        .await
                        .expect("supersede the existing writer lease");
                    Ok(())
                }
            }
        })
    })
}

pub(super) fn expect_exact_frame(frame: Option<CommandFrame>) -> StopExactCommand {
    expect_exact_frame_for_epoch(frame, Some(EPOCH))
}

fn expect_exact_frame_for_epoch(
    frame: Option<CommandFrame>,
    epoch: Option<&str>,
) -> StopExactCommand {
    let Some(CommandFrame::StopExact(frame)) = frame else {
        panic!("expected agent.stop_exact for the committed failure, got {frame:?}");
    };
    assert_eq!(frame.payload.run_id, RUN.to_string());
    assert_eq!(frame.payload.terminal_id, TERM.to_string());
    assert_eq!(frame.payload.expected_host_epoch.as_deref(), epoch);
    frame
}

pub(super) fn stop_reply(request_id: String, epoch: &str) -> ReplyFrame {
    ReplyFrame::Ok(OkReply {
        frame_type: ReplyTag,
        v: CONTRACT_VERSION,
        request_id,
        ok: TrueFlag,
        result: ReplyResult::StopExact(StopExactResult {
            status: StopExactStatus::Stopped,
            observed_host_epoch: Some(epoch.into()),
        }),
    })
}

#[tokio::test]
async fn prompt_failure_revokes_before_exact_stop_and_completes_once() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke(&fixture, RevokeResponse::Incomplete);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        ..fixture.services()
    };
    let request = submit(failure(RUN), Some(&services));
    tokio::pin!(request);
    let frame = tokio::time::timeout(EFFECT_BOUND, async {
        tokio::select! {
            reply = &mut request => panic!("request completed before exact stop: {}", reply.status()),
            command = commands.recv() => expect_exact_frame(command),
        }
    })
    .await?;
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN)],
    );
    commands.resolve(stop_reply(frame.request_id, EPOCH));
    expect_response(
        tokio::time::timeout(EFFECT_BOUND, request).await?,
        StatusCode::OK,
        json!({ "failed": true }),
    )
    .await?;
    expect_response(
        submit(failure(RUN), Some(&services)).await,
        StatusCode::OK,
        json!({ "failed": false }),
    )
    .await?;
    let (status, marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    assert_eq!(status, "error");
    assert_exact_marker(&marker, false);
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN), Effect::Completion(RUN)],
    );
    Ok(())
}

#[tokio::test]
async fn prompt_failure_completes_after_revoke_and_stop_timeouts() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke(&fixture, RevokeResponse::Withhold);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        ..fixture.services()
    };
    let response = tokio::time::timeout(EFFECT_BOUND, async {
        let request = submit(failure(RUN), Some(&services));
        tokio::pin!(request);
        tokio::select! {
            reply = &mut request => panic!("request completed before exact stop: {}", reply.status()),
            command = commands.recv() => { expect_exact_frame(command); }
        }
        request.await
    })
    .await?;
    expect_response(response, StatusCode::OK, json!({ "failed": true })).await?;
    let (status, marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    assert_eq!(status, "error");
    assert_exact_marker(&marker, true);
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN), Effect::Completion(RUN)],
    );
    Ok(())
}

#[tokio::test]
async fn prompt_failure_starts_no_further_effect_after_losing_the_lease() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke(&fixture, RevokeResponse::SupersedeLease);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        ..fixture.services()
    };
    let response = tokio::time::timeout(EFFECT_BOUND, async {
        tokio::select! {
            command = commands.recv() => panic!("stale authority sent a command: {command:?}"),
            reply = submit(failure(RUN), Some(&services)) => reply,
        }
    })
    .await?;
    expect_response(response, StatusCode::OK, json!({ "failed": true })).await?;
    let (status, marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    assert_eq!(status, "error");
    assert_exact_marker(&marker, true);
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN)],
    );
    Ok(())
}

#[tokio::test]
async fn prompt_failure_refuses_another_requests_proof_and_a_wrong_epoch() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let sender = hub.registry.command_sender(NODE).unwrap();
    let revoke = observe_revoke(&fixture, RevokeResponse::Incomplete);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        ..fixture.services()
    };
    let response = tokio::time::timeout(EFFECT_BOUND, async {
        let request = submit(failure(RUN), Some(&services));
        tokio::pin!(request);
        let original = tokio::select! {
            reply = &mut request => panic!("request completed before exact stop: {}", reply.status()),
            command = commands.recv() => expect_exact_frame(command),
        };
        let other_id = Uuid::new_v4();
        let other_terminal = Uuid::new_v4();
        let mut other = original.clone();
        other.request_id = other_id.to_string();
        other.payload.terminal_id = other_terminal.to_string();
        let exchange = async {
            let answer = async {
                let Some(CommandFrame::StopExact(other)) = commands.recv().await else {
                    panic!("expected the other exact stop request");
                };
                assert_eq!(other.request_id, other_id.to_string());
                assert_eq!(other.payload.terminal_id, other_terminal.to_string());
                commands.resolve(stop_reply(other.request_id, EPOCH));
            };
            let (reply, ()) = tokio::join!(
                sender.request(other_id, CommandFrame::StopExact(other)),
                answer,
            );
            assert_eq!(reply, Some(stop_reply(other_id.to_string(), EPOCH)));
        };
        tokio::select! {
            biased;
            reply = &mut request => panic!("request completed without matching proof: {}", reply.status()),
            () = exchange => {}
        }
        commands.resolve(stop_reply(original.request_id, "different-host-epoch"));
        request.await
    })
    .await?;
    expect_response(response, StatusCode::OK, json!({ "failed": true })).await?;
    let (status, marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    assert_eq!(status, "error");
    assert_exact_marker(&marker, true);
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN), Effect::Completion(RUN)],
    );
    Ok(())
}

async fn install_commit_probe(pool: &Pool, wait: bool) -> Result<()> {
    let mut client = pool.get().await?;
    let setup = client.transaction().await?;
    setup.batch_execute("SET LOCAL ROLE NONE").await?;
    let action = if wait {
        format!("PERFORM pg_advisory_xact_lock({COMMIT_GATE});")
    } else {
        "RAISE check_violation USING MESSAGE = 'fixture deferred commit rejection';".into()
    };
    setup
        .batch_execute(&format!(
            "CREATE FUNCTION test_prompt_failure_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {action} RETURN NEW; END; $$;
         CREATE CONSTRAINT TRIGGER test_prompt_failure_commit
         AFTER UPDATE ON agent_runs DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         WHEN (NEW.status = 'error') EXECUTE FUNCTION test_prompt_failure_commit();"
        ))
        .await?;
    setup.commit().await?;
    Ok(())
}

#[tokio::test]
async fn prompt_failure_does_not_start_effects_if_commit_is_rejected() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    install_commit_probe(&fixture.pool, false).await?;
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke(&fixture, RevokeResponse::Incomplete);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        ..fixture.services()
    };
    let response = tokio::time::timeout(EFFECT_BOUND, async {
        tokio::select! {
            biased;
            command = commands.recv() => panic!("rejected commit sent a command: {command:?}"),
            reply = submit(failure(RUN), Some(&services)) => reply,
        }
    })
    .await?;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        prompt_stop_marker(&fixture.pool, RUN).await?,
        ("running".into(), Value::Null),
    );
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn prompt_failure_starts_no_effects_with_an_indeterminate_commit() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    install_commit_probe(&fixture.pool, true).await?;
    let mut client = fixture.pool.get().await?;
    let gate = client.transaction().await?;
    gate.batch_execute("SET LOCAL ROLE NONE").await?;
    gate.query_one("SELECT pg_advisory_xact_lock($1)", &[&COMMIT_GATE])
        .await?;
    let gate_pid: i32 = gate.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke(&fixture, RevokeResponse::Incomplete);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        ..fixture.services()
    };
    let kill_commit = async {
        loop {
            gate.execute("SELECT pg_stat_clear_snapshot()", &[]).await?;
            let row = gate.query_opt(
                "SELECT locks.pid FROM pg_locks locks JOIN pg_stat_activity activity USING (pid)
                 WHERE locks.locktype = 'advisory' AND NOT locks.granted
                   AND $1 = ANY(pg_blocking_pids(locks.pid)) AND activity.query = 'COMMIT'",
                &[&gate_pid],
            ).await?;
            if let Some(row) = row {
                let pid: i32 = row.get(0);
                let killed: bool = gate
                    .query_one("SELECT pg_terminate_backend($1)", &[&pid])
                    .await?
                    .get(0);
                anyhow::ensure!(
                    killed,
                    "test backend must terminate before acknowledging commit"
                );
                return Ok::<_, anyhow::Error>(());
            }
            tokio::task::yield_now().await;
        }
    };
    let request = async {
        tokio::select! {
            biased;
            command = commands.recv() => panic!("unconfirmed commit sent a command: {command:?}"),
            reply = submit(failure(RUN), Some(&services)) => reply,
        }
    };
    let (terminated, response) =
        tokio::time::timeout(EFFECT_BOUND, async { tokio::join!(kill_commit, request) }).await?;
    terminated?;
    gate.rollback().await?;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        prompt_stop_marker(&fixture.pool, RUN).await?,
        ("running".into(), Value::Null),
    );
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    Ok(())
}

struct AcknowledgingCompletion<'a>(&'a Fixture);

impl CompletionDelivery for AcknowledgingCompletion<'_> {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async move {
            let CompletionHandoff::Existing { run_id, .. } = handoff else {
                panic!("a replay must hand off the existing terminal run");
            };
            let acknowledged = self
                .0
                .pool
                .get()
                .await
                .expect("read the completion fixture")
                .execute(
                    "DELETE FROM completion_subscribers WHERE completion_id = $1",
                    &[&run_id],
                )
                .await
                .expect("acknowledge the retained completion subscriber");
            assert_eq!(acknowledged, 1, "completion has exactly one pending waiter");
            self.0
                .effects
                .0
                .lock()
                .unwrap()
                .push(Effect::Completion(run_id));
            Ok(())
        })
    }
}

async fn commit_failure_without_effects(fixture: &Fixture) -> Result<()> {
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
            &[&RUN, &PARENT],
        )
        .await?;
    let failure = RemotePromptFailure {
        machine_id: NODE,
        run_id: RUN,
        reason: "fixture prompt delivery failed",
        held_terminals: &[],
    };
    let outcome =
        settle_remote_prompt_delivery_failure(&fixture.pool, Arc::new(|_| {}), &failure).await?;
    assert!(matches!(
        outcome,
        RemotePromptFailureOutcome::Settled { terminal: Some(_) }
    ));
    let (status, marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    assert_eq!(status, "error");
    assert_exact_marker(&marker, true);
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replay_recovers_a_commit_whose_acknowledgment_was_lost() -> Result<()> {
    if let Some(effects) = replay_prompt_failure_effects(false, "another-host-epoch").await? {
        assert_eq!(effects, [Effect::Revoke(RUN), Effect::Completion(RUN)]);
    }
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replay_does_not_deliver_an_acknowledged_completion_again() -> Result<()> {
    if let Some(effects) = replay_prompt_failure_effects(true, "another-host-epoch").await? {
        assert_eq!(effects, [Effect::Revoke(RUN)]);
    }
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replay_records_matching_epoch_stop_only() -> Result<()> {
    if let Some(effects) = replay_prompt_failure_effects(false, EPOCH).await? {
        assert_eq!(effects, [Effect::Revoke(RUN), Effect::Completion(RUN)]);
    }
    Ok(())
}

#[tokio::test]
async fn prompt_failure_retries_epochless_stop_and_completes_once() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE terminals SET state = 'pending', locator = NULL, locator_key = NULL,
             host_epoch = NULL, process = NULL WHERE id = $1",
            &[&TERM],
        )
        .await?;
    client
        .execute(
            "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
            &[&RUN, &PARENT],
        )
        .await?;
    drop(client);

    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke_for_epoch(&fixture, RevokeResponse::Incomplete, None);
    let delivery = AcknowledgingCompletion(&fixture);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };

    let request = submit(failure(RUN), Some(&services));
    tokio::pin!(request);
    let frame = tokio::time::timeout(EFFECT_BOUND, async {
        tokio::select! {
            reply = &mut request => {
                expect_response(reply, StatusCode::OK, json!({ "failed": true }))
                    .await
                    .expect("the pending attempt must settle");
                let (status, marker) = prompt_stop_marker(&fixture.pool, RUN)
                    .await
                    .expect("read the settled pending attempt");
                assert_eq!(status, "error");
                assert_marker_for_epoch(&marker, None, true);
                panic!("completion followed the committed failure without the null-epoch stop");
            }
            command = commands.recv() => expect_exact_frame_for_epoch(command, None),
        }
    })
    .await?;
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN)]
    );
    let (status, marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    assert_eq!(status, "error");
    assert_marker_for_epoch(&marker, None, true);
    commands.resolve(stop_reply(frame.request_id.clone(), EPOCH));
    expect_response(
        tokio::time::timeout(EFFECT_BOUND, request).await?,
        StatusCode::OK,
        json!({ "failed": true }),
    )
    .await?;
    assert_eq!(
        prompt_stop_marker(&fixture.pool, RUN).await?,
        (status.clone(), marker.clone())
    );

    let replay = replay_held_prompt_failure(&services, RUN);
    tokio::pin!(replay);
    tokio::time::timeout(EFFECT_BOUND, async {
        let retry = tokio::select! {
            result = &mut replay => panic!("replay completed before the null-epoch stop: {result:?}"),
            command = commands.recv() => expect_exact_frame_for_epoch(command, None),
        };
        assert_eq!(retry.payload, frame.payload);
        assert_ne!(retry.request_id, frame.request_id);
        assert_eq!(
            fixture.effects.0.lock().unwrap().as_slice(),
            [
                Effect::Revoke(RUN),
                Effect::Completion(RUN),
                Effect::Revoke(RUN)
            ]
        );
        commands.resolve(ReplyFrame::Ok(OkReply {
            frame_type: ReplyTag,
            v: CONTRACT_VERSION,
            request_id: retry.request_id,
            ok: TrueFlag,
            result: ReplyResult::StopExact(StopExactResult {
                status: StopExactStatus::Absent,
                observed_host_epoch: Some(EPOCH.into()),
            }),
        }));
        replay.await
    })
    .await??;
    assert_eq!(
        prompt_stop_marker(&fixture.pool, RUN).await?,
        (status, marker)
    );
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [
            Effect::Revoke(RUN),
            Effect::Completion(RUN),
            Effect::Revoke(RUN)
        ]
    );
    Ok(())
}

async fn replay_prompt_failure_effects(
    already_delivered: bool,
    observed_epoch: &str,
) -> Result<Option<Vec<Effect>>> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(None);
    };
    commit_failure_without_effects(&fixture).await?;
    let (_, mut expected_marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    assert_exact_marker(&expected_marker, true);
    let delivery = AcknowledgingCompletion(&fixture);
    if already_delivered {
        delivery
            .deliver_completion(CompletionHandoff::Existing {
                run_id: RUN,
                message: None,
            })
            .await
            .expect("acknowledge the completion before replay");
        fixture.effects.0.lock().unwrap().clear();
    }

    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke(&fixture, RevokeResponse::Incomplete);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };
    let replay = replay_held_prompt_failure(&services, RUN);
    tokio::pin!(replay);
    tokio::time::timeout(EFFECT_BOUND, async {
        let frame = tokio::select! {
            result = &mut replay => panic!("replay returned before exact stop: {result:?}"),
            command = commands.recv() => expect_exact_frame(command),
        };
        assert_eq!(
            fixture.effects.0.lock().unwrap().as_slice(),
            [Effect::Revoke(RUN)]
        );
        // Other epochs cannot prove group stop. That hold must never starve a waiter.
        commands.resolve(stop_reply(frame.request_id, observed_epoch));
        replay.await
    })
    .await??;
    let (status, marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    assert_eq!(status, "error");
    expected_marker["terminal_stop_pending"] = json!(observed_epoch != EPOCH);
    assert_eq!(marker, expected_marker);
    let pending = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM completion_subscribers WHERE completion_id = $1",
            &[&RUN],
        )
        .await?
        .get::<_, i64>(0);
    assert_eq!(pending, 0);
    let effects = std::mem::take(&mut *fixture.effects.0.lock().unwrap());
    Ok(Some(effects))
}

#[tokio::test]
async fn prompt_failure_retries_revoke_after_stop_and_completion() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    committed_prompt_failure_with_unconfirmed_revoke(&fixture).await?;
    gobby_agents::spawn_resume_metadata::record_provider_native_session(
        &fixture.pool,
        RUN,
        NODE,
        CHILD,
        "late-native-id",
    )
    .await?;
    let provider_id: String = fixture.pool.get().await?.query_one(
        "SELECT resume_metadata_json ->> 'provider_native_session_id' FROM agent_runs WHERE id = $1",
        &[&RUN],
    ).await?.get(0);
    assert_eq!(provider_id, "late-native-id");
    retry_prompt_revoke(&fixture, false).await
}

#[tokio::test]
async fn prompt_failure_keeps_revoke_owed_when_its_owner_loses_the_lease() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    committed_prompt_failure_with_unconfirmed_revoke(&fixture).await?;
    retry_prompt_revoke(&fixture, true).await
}

async fn committed_prompt_failure_with_unconfirmed_revoke(fixture: &Fixture) -> Result<()> {
    commit_failure_without_effects(fixture).await?;
    let (status, mut marker) = prompt_stop_marker(&fixture.pool, RUN).await?;
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke(fixture, RevokeResponse::Incomplete);
    let delivery = AcknowledgingCompletion(fixture);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };
    let replay = replay_held_prompt_failure(&services, RUN);
    tokio::pin!(replay);
    tokio::time::timeout(EFFECT_BOUND, async {
        let frame = tokio::select! {
            outcome = &mut replay => panic!("first replay returned before stop: {outcome:?}"),
            command = commands.recv() => expect_exact_frame(command),
        };
        assert_eq!(
            fixture.effects.0.lock().unwrap().as_slice(),
            [Effect::Revoke(RUN)]
        );
        commands.resolve(stop_reply(frame.request_id, EPOCH));
        replay.await
    })
    .await??;
    marker["terminal_stop_pending"] = json!(false);
    assert_eq!(
        prompt_stop_marker(&fixture.pool, RUN).await?,
        (status, marker)
    );
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN), Effect::Completion(RUN)]
    );
    Ok(())
}

fn observe_retry(fixture: &Fixture, supersede: bool) -> RevokeRun {
    let pool = fixture.pool.clone();
    let effects = fixture.effects.0.clone();
    Arc::new(move |run_id| {
        let pool = pool.clone();
        let effects = effects.clone();
        Box::pin(async move {
            effects.lock().unwrap().push(Effect::Revoke(run_id));
            if supersede {
                pool.get()
                    .await
                    .expect("read the runtime fixture")
                    .execute(
                        "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                        &[&DEPLOYMENT],
                    )
                    .await
                    .expect("transfer ownership before the revoke receipt can be stored");
            }
            Ok(())
        })
    })
}

async fn retry_prompt_revoke(fixture: &Fixture, supersede: bool) -> Result<()> {
    let before = prompt_stop_marker(&fixture.pool, RUN).await?;
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_retry(fixture, supersede);
    let delivery = AcknowledgingCompletion(fixture);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };

    let retry =
        tokio::time::timeout(EFFECT_BOUND, replay_held_prompt_failure(&services, RUN)).await?;
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [
            Effect::Revoke(RUN),
            Effect::Completion(RUN),
            Effect::Revoke(RUN)
        ],
        "revocation is still owed after stop and completion"
    );
    if supersede {
        assert!(matches!(
            retry,
            Err(RunReadError::Transaction(TransactionError::Stale(_)))
        ));
        let fresh_pool = Pool::build(
            fixture._database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-node-prompt-revoke-retry".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(DEPLOYMENT, 2));
        let fresh_revoke = observe_retry(fixture, false);
        let fresh_services = PromptFailureServices {
            pool: &fresh_pool,
            nodes: Some(&hub),
            revoke: Some(&fresh_revoke),
            completion: &delivery,
            ..fixture.services()
        };
        replay_held_prompt_failure(&fresh_services, RUN).await?;
        replay_held_prompt_failure(&fresh_services, RUN).await?;
    } else {
        retry?;
        replay_held_prompt_failure(&services, RUN).await?;
    }
    let mut expected = vec![
        Effect::Revoke(RUN),
        Effect::Completion(RUN),
        Effect::Revoke(RUN),
    ];
    if supersede {
        expected.push(Effect::Revoke(RUN));
    }
    assert_eq!(*fixture.effects.0.lock().unwrap(), expected);
    assert_eq!(prompt_stop_marker(&fixture.pool, RUN).await?, before);
    tokio::select! {
        biased;
        command = commands.recv() => panic!("revocation retry sent a second stop: {command:?}"),
        () = std::future::ready(()) => {}
    }
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replays_a_committed_terminal_less_completion() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let client = fixture.pool.get().await?;
    client
        .execute(
            "UPDATE agent_runs SET terminal_id = NULL WHERE id = $1",
            &[&RUN],
        )
        .await?;
    client
        .execute(
            "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
            &[&RUN, &PARENT],
        )
        .await?;
    drop(client);
    let failure = RemotePromptFailure {
        machine_id: NODE,
        run_id: RUN,
        reason: "fixture prompt delivery failed",
        held_terminals: &[],
    };
    let outcome =
        settle_remote_prompt_delivery_failure(&fixture.pool, Arc::new(|_| {}), &failure).await?;
    assert!(matches!(
        outcome,
        RemotePromptFailureOutcome::Settled { terminal: None }
    ));
    assert_eq!(
        prompt_stop_marker(&fixture.pool, RUN).await?,
        ("error".to_owned(), Value::Null)
    );
    assert!(fixture.effects.0.lock().unwrap().is_empty());

    let revoke = observe_retry(&fixture, false);
    let delivery = AcknowledgingCompletion(&fixture);
    let services = PromptFailureServices {
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };
    replay_held_prompt_failure(&services, RUN).await?;
    replay_held_prompt_failure(&services, RUN).await?;
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN), Effect::Completion(RUN)]
    );
    assert_eq!(
        prompt_stop_marker(&fixture.pool, RUN).await?,
        ("error".to_owned(), Value::Null)
    );
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replays_completion_when_an_exact_terminal_is_no_longer_linked() -> Result<()>
{
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    commit_failure_without_effects(&fixture).await?;
    let before = prompt_stop_marker(&fixture.pool, RUN).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE agent_runs SET terminal_id = NULL WHERE id = $1",
            &[&RUN],
        )
        .await?;
    let revoke = observe_retry(&fixture, false);
    let delivery = AcknowledgingCompletion(&fixture);
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };
    tokio::time::timeout(EFFECT_BOUND, async {
        tokio::select! {
            biased;
            command = commands.recv() => panic!("unlinked terminal received a stop: {command:?}"),
            result = replay_held_prompt_failure(&services, RUN) => result,
        }
    })
    .await??;
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN), Effect::Completion(RUN)]
    );
    assert_eq!(prompt_stop_marker(&fixture.pool, RUN).await?, before);
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replay_leaves_an_unrelated_terminal_less_error_alone() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    let client = fixture.pool.get().await?;
    client.execute(
        "UPDATE agent_runs SET terminal_id = NULL, status = 'error', error = 'unrelated error' WHERE id = $1",
        &[&RUN],
    ).await?;
    client
        .execute(
            "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
            &[&RUN, &PARENT],
        )
        .await?;
    let revoke = observe_retry(&fixture, false);
    let delivery = AcknowledgingCompletion(&fixture);
    let services = PromptFailureServices {
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };
    replay_held_prompt_failure(&services, RUN).await?;
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    let pending: i64 = client
        .query_one(
            "SELECT count(*) FROM completion_subscribers WHERE completion_id = $1",
            &[&RUN],
        )
        .await?
        .get(0);
    assert_eq!(pending, 1);
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replay_refuses_an_owed_revoke_for_another_machine() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    commit_failure_without_effects(&fixture).await?;
    let client = fixture.pool.get().await?;
    let mismatched = json!({ "run_id": RUN, "machine_id": HUB, "revoke_pending": true });
    client
        .execute(
            "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json ||
            jsonb_build_object('remote_prompt_failure', $2::jsonb) WHERE id = $1",
            &[&RUN, &mismatched],
        )
        .await?;
    let revoke = observe_retry(&fixture, false);
    let delivery = AcknowledgingCompletion(&fixture);
    let services = PromptFailureServices {
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };
    let result = replay_held_prompt_failure(&services, RUN).await;
    assert!(
        result.is_err(),
        "mismatched revoke ownership must be reported"
    );
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    let still_owed: Value = client
        .query_one(
            "SELECT resume_metadata_json -> 'remote_prompt_failure' FROM agent_runs WHERE id = $1",
            &[&RUN],
        )
        .await?
        .get(0);
    assert_eq!(still_owed, mismatched);
    let matching = json!({ "run_id": RUN, "machine_id": NODE, "revoke_pending": true });
    client
        .execute(
            "UPDATE agent_runs SET resume_metadata_json =
             jsonb_set(resume_metadata_json, '{remote_prompt_failure}', $2) WHERE id = $1",
            &[&RUN, &matching],
        )
        .await?;
    replay_held_prompt_failure(&services, RUN).await?;
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN), Effect::Completion(RUN)]
    );
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replay_pass_rotates_refused_records_behind_later_work() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    commit_failure_without_effects(&fixture).await?;
    let client = fixture.pool.get().await?;
    client.execute(
        "WITH refused AS MATERIALIZED (SELECT gen_random_uuid() AS id, n FROM generate_series(1, 17) AS n)
         INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status,
                                 completed_at, resume_metadata_json)
         SELECT id, $1, $2, 'codex', 'fixture', 'error', '2024-01-01',
                jsonb_build_object('remote_prompt_failure', CASE WHEN n % 2 = 0
                    THEN to_jsonb('malformed'::text)
                    ELSE jsonb_build_object('run_id', id, 'machine_id', $3::uuid, 'revoke_pending', true)
                END)
         FROM refused",
        &[&NODE, &PARENT, &HUB],
    ).await?;
    let revoke = observe_retry(&fixture, false);
    let delivery = AcknowledgingCompletion(&fixture);
    let services = PromptFailureServices {
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };
    assert_eq!(replay_prompt_failure_pass(&services).await?, 16);
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    assert_eq!(replay_prompt_failure_pass(&services).await?, 16);
    assert_eq!(
        fixture.effects.0.lock().unwrap().as_slice(),
        [Effect::Revoke(RUN), Effect::Completion(RUN)]
    );
    let (unattempted, refused): (i64, i64) = {
        let row = client.query_one(
            "SELECT count(*) FILTER (WHERE NOT (resume_metadata_json ? 'remote_prompt_retry_at')),
                    count(*) FILTER (WHERE resume_metadata_json ->> 'remote_prompt_failure' = 'malformed' OR
                     resume_metadata_json #> '{remote_prompt_failure,revoke_pending}' = 'true'::jsonb)
             FROM agent_runs WHERE id <> $1 AND resume_metadata_json ? 'remote_prompt_failure'",
            &[&RUN],
        ).await?;
        (row.get(0), row.get(1))
    };
    assert_eq!(unattempted, 0);
    assert_eq!(refused, 17);
    assert_exact_marker(&prompt_stop_marker(&fixture.pool, RUN).await?.1, true);
    Ok(())
}

#[tokio::test]
async fn prompt_failure_replay_refuses_a_superseded_lease() -> Result<()> {
    let Some(fixture) = Fixture::new().await? else {
        return Ok(());
    };
    commit_failure_without_effects(&fixture).await?;
    let before = prompt_stop_marker(&fixture.pool, RUN).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    let hub = fixture.hub();
    let (connection, _close, mut commands) = hub.registry.register(NODE);
    assert!(hub.registry.mark_live(NODE, connection));
    let revoke = observe_revoke(&fixture, RevokeResponse::Incomplete);
    let delivery = AcknowledgingCompletion(&fixture);
    let services = PromptFailureServices {
        nodes: Some(&hub),
        revoke: Some(&revoke),
        completion: &delivery,
        ..fixture.services()
    };
    let replay = tokio::time::timeout(EFFECT_BOUND, async {
        tokio::select! {
            biased;
            command = commands.recv() => panic!("stale replay sent a command: {command:?}"),
            result = replay_held_prompt_failure(&services, RUN) => result,
        }
    })
    .await?;
    assert!(matches!(
        replay,
        Err(RunReadError::Transaction(TransactionError::Stale(_)))
    ));
    assert_eq!(prompt_stop_marker(&fixture.pool, RUN).await?, before);
    assert!(fixture.effects.0.lock().unwrap().is_empty());
    Ok(())
}
