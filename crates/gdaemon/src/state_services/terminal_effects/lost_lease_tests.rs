//! Terminal effects after the lease behind the serve pool was lost, before any teardown ran.

use gobby_core::write_fence::WriteFence;
use gobby_terminals::ws::{CreateTerminal, TerminalEffects};

use super::*;
use crate::cron_runtime::test_support::TestDb;
use crate::lifecycle::worker_ops::tests::Rig;

fn effects_over(pool: Arc<Pool>, rig: &Rig) -> TerminalWsEffects<FakeWorker> {
    let ops = WorkerOps::new(watch::channel(Some(rig.ops.clone())).1);
    TerminalWsEffects {
        pool,
        host: None,
        ops: Some(Arc::new(ops)),
        #[cfg(unix)]
        native_gate: None,
    }
}

/// Effects over a pool that is armed with `fence` and never connects.
fn effects(fence: &WriteFence, rig: &Rig) -> TerminalWsEffects<FakeWorker> {
    let pool = Pool::build(
        "postgresql://unused@127.0.0.1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-lost-terminal".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("build without connecting")
    .with_fence(fence.clone());
    effects_over(Arc::new(pool), rig)
}

async fn held() -> tokio::sync::OwnedMutexGuard<()> {
    Arc::new(tokio::sync::Mutex::new(())).lock_owned().await
}

fn create() -> CreateTerminal {
    CreateTerminal {
        project_id: "synthetic-project".into(),
        rows: 24,
        cols: 80,
        cwd: None,
        command: Vec::new(),
        terminal_theme: None,
    }
}

#[tokio::test(start_paused = true)]
async fn after_the_loss_no_terminal_effect_reaches_the_worker() {
    let (_, terminal, request) = fixture();
    let held = held().await;
    let created = Uuid::from_u128(9);
    let answers = [
        json!({"outcome": "delivered", "reason": null}),
        json!({"success": true, "terminal_id": created, "error": null, "error_detail": null}),
        json!({"applied": true}),
        json!({"killed": true, "error": null}),
    ];
    // Answered twice, so a frame that wrongly follows the loss gets a success.
    let rig = rig(answers.iter().chain(&answers).cloned().map(Answer::Reply));
    let fence = WriteFence::new("terminallost0001", 1);
    let effects = effects(&fence, &rig);
    assert!(!effects.authority_lost());

    assert!(matches!(
        effects.operator_write(&held, &terminal, &request).await,
        Ok(OperatorWriteOutcome::Delivered)
    ));
    assert_eq!(effects.create(create()).await.terminal_id, Some(created));
    assert!(effects.resize(&terminal, 30, 96).await.is_ok());
    assert_eq!(effects.kill(&terminal).await, Ok(true));
    let before = rig.worker.ops();
    assert_eq!(before.len(), 4, "{before:?}");

    fence.mark_lost();
    let written = effects.operator_write(&held, &terminal, &request).await;
    let after_create = effects.create(create()).await;
    let resized = effects.resize(&terminal, 40, 120).await;
    let killed = effects.kill(&terminal).await;

    assert_eq!(rig.worker.ops(), before, "no frame follows the loss");
    assert!(effects.authority_lost());
    assert!(matches!(written, Ok(outcome) if outcome == unavailable()));
    assert!(!after_create.success && after_create.terminal_id.is_none());
    assert_eq!(
        after_create.error_detail.as_deref(),
        Some("the worker is unavailable")
    );
    assert!(resized.is_err());
    assert_eq!(killed, Err("the worker is unavailable".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn a_terminal_effect_queued_before_the_loss_is_refused_at_its_dispatch() {
    let (_, terminal, request) = fixture();
    let held = held().await;
    let rig = rig([
        Answer::Held(json!({"outcome": "delivered", "reason": null})),
        Answer::Reply(json!({"killed": true, "error": null})),
    ]);
    let fence = WriteFence::new("terminallost0002", 1);
    let effects = effects(&fence, &rig);
    let mut in_flight = effects.operator_write(&held, &terminal, &request);
    assert!(futures_util::poll!(in_flight.as_mut()).is_pending());
    tokio::task::yield_now().await;
    assert_eq!(rig.worker.ops(), [OP]);
    let mut queued = effects.kill(&terminal);
    assert!(futures_util::poll!(queued.as_mut()).is_pending());

    fence.mark_lost();
    rig.worker.release();
    let written = in_flight.await;
    let killed = queued.await;

    assert_eq!(rig.worker.ops(), [OP], "the queued kill sent no frame");
    assert!(
        matches!(written, Ok(OperatorWriteOutcome::Delivered)),
        "the frame written before the loss keeps its true result"
    );
    assert_eq!(killed, Err("the worker is unavailable".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn a_resize_queued_before_the_loss_sends_no_frame() {
    let (_, terminal, request) = fixture();
    let held = held().await;
    let rig = rig([
        Answer::Held(json!({"outcome": "delivered", "reason": null})),
        Answer::Reply(json!({"applied": true})),
    ]);
    let fence = WriteFence::new("terminallost0003", 1);
    let effects = effects(&fence, &rig);
    let mut in_flight = effects.operator_write(&held, &terminal, &request);
    assert!(futures_util::poll!(in_flight.as_mut()).is_pending());
    tokio::task::yield_now().await;
    assert_eq!(rig.worker.ops(), [OP]);
    let mut queued = effects.resize(&terminal, 40, 120);
    assert!(futures_util::poll!(queued.as_mut()).is_pending());

    fence.mark_lost();
    rig.worker.release();
    let written = in_flight.await;
    let resized = queued.await;

    assert_eq!(rig.worker.ops(), [OP], "the queued resize sent no frame");
    assert!(matches!(written, Ok(OperatorWriteOutcome::Delivered)));
    assert!(resized.is_err());
}

/// The terminal tools' keys, held-text clear and termination, queued behind another call.
#[tokio::test(start_paused = true)]
async fn terminal_tool_effects_queued_before_the_loss_send_no_frame() {
    let (_, terminal, request) = fixture();
    let held = held().await;
    let rig = rig([
        Answer::Held(json!({"outcome": "delivered", "reason": null})),
        Answer::Reply(json!({"_type": "Delivered"})),
        Answer::Reply(json!({"_type": "ComposerCleared"})),
        Answer::Reply(json!({"killed": true, "error": null})),
    ]);
    let fence = WriteFence::new("terminallost0004", 1);
    let effects = effects(&fence, &rig);
    let tools = TerminalToolEffects {
        ops: WorkerOps::new(watch::channel(Some(rig.ops.clone())).1),
        invoke_budget: INVOKE_DEADLINE,
        #[cfg(unix)]
        native_gate: None,
    }
    .under_lease(&effects.pool);
    let mut in_flight = effects.operator_write(&held, &terminal, &request);
    assert!(futures_util::poll!(in_flight.as_mut()).is_pending());
    tokio::task::yield_now().await;
    assert_eq!(rig.worker.ops(), [OP]);
    let session = Uuid::from_u128(1).to_string();
    let mut typed = Box::pin(tools.write_terminal(json!({"terminal_id": terminal.id})));
    let mut cleared = Box::pin(tools.send_keys_target_refusal(&session, None, true, false));
    let mut ended = Box::pin(tools.terminate_terminal(&terminal));
    assert!(futures_util::poll!(typed.as_mut()).is_pending());
    assert!(futures_util::poll!(cleared.as_mut()).is_pending());
    assert!(futures_util::poll!(ended.as_mut()).is_pending());

    fence.mark_lost();
    rig.worker.release();
    let written = in_flight.await;
    let (typed, cleared, ended) = tokio::join!(typed, cleared, ended);

    assert_eq!(rig.worker.ops(), [OP], "a queued tool call sent a frame");
    assert!(matches!(written, Ok(OperatorWriteOutcome::Delivered)));
    assert!(matches!(typed, Err(OpError::NotServing)));
    assert!(matches!(cleared, Err(OpError::NotServing)));
    assert!(matches!(ended, Err(OpError::NotServing)));
}

#[tokio::test]
async fn terminal_reads_still_answer_after_the_loss() -> anyhow::Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let fence = WriteFence::new("cron-job-fence", 1);
    db.pool.rebind_fence(fence.clone());
    let effects = effects_over(Arc::clone(&db.pool), &rig([]));
    fence.mark_lost();

    let absent = Uuid::from_u128(7);
    assert!(matches!(effects.terminal(absent).await, Ok(None)));
    assert!(matches!(effects.machine_owner(absent).await, Ok(None)));
    assert_eq!(effects.history_lines().await?, ATTACH_HISTORY_LINES);
    Ok(())
}
