use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::future::BoxFuture;
use gobby_core::family::websocket::{WsClaimPort, WsConnection, WsConnectionId};

use super::*;
use crate::startup::gate::tests::hub::{Hub, hub_case};
use crate::startup::gate::{GateError, StartGate};

pub(super) struct FencedChat {
    pool: Arc<Pool>,
    pub(super) preparing: Notify,
    pub(super) allow_prepare: Notify,
    attempted_streams: Mutex<Vec<String>>,
    write_failure: Mutex<Option<String>>,
}

impl FencedChat {
    pub(super) fn record_write_failure(&self, error: anyhow::Error) -> TurnStreamError {
        *self.write_failure.lock().unwrap() = Some(format!("{error:?}"));
        TurnStreamError::Internal
    }

    pub(super) async fn save_answer(&self, request: &TurnRequest) -> Result<()> {
        self.attempted_streams
            .lock()
            .unwrap()
            .push(request.request_id.clone());
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "INSERT INTO retirement_answers (session_id, request_id) VALUES ($1, $2)",
                    &[&request.target.session_id, &request.request_id],
                )
                .await?;
                Ok(())
            })
            .await
    }
}

#[derive(Default)]
struct SecondAdmission {
    attempts: AtomicUsize,
    entered: Notify,
    allow: Notify,
}

impl StartGate for SecondAdmission {
    fn run<'a>(&'a self, _: &'a mut ActiveDaemonLease) -> BoxFuture<'a, Result<(), GateError>> {
        Box::pin(async move {
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 1 {
                self.entered.notify_one();
                self.allow.notified().await;
            }
            Ok(())
        })
    }
}

async fn answers(hub: &Hub) -> Result<Vec<(String, String)>> {
    let rows = hub
        .admin
        .client
        .query(
            &format!(
                "SELECT session_id, request_id FROM {}.retirement_answers ORDER BY position",
                hub.schema()
            ),
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

#[tokio::test]
async fn lease_loss_retires_old_chat_before_a_fresh_fence_admits_turns() -> Result<()> {
    hub_case(async |hub| {
        let schema = hub.schema();
        hub.admin
            .client
            .batch_execute(&format!(
                "GRANT SELECT ON {schema}.deployment_runtime TO gobby_daemon_runtime; \
                 CREATE TABLE {schema}.retirement_answers (\
                 position bigint GENERATED ALWAYS AS IDENTITY, session_id text NOT NULL, \
                 request_id text PRIMARY KEY); \
                 GRANT SELECT, INSERT ON {schema}.retirement_answers TO gobby_daemon_runtime; \
                 GRANT USAGE ON ALL SEQUENCES IN SCHEMA {schema} TO gobby_daemon_runtime"
            ))
            .await?;
        let home = hub.home.path();
        let lease = Arc::new(NamedLock::new(hub.lease()?));
        let pool = hub.pool("gobby-gdaemon-chat-retirement")?;
        pool.revoke_fence();
        let gate = Arc::new(SecondAdmission::default());
        let supervisor = BackendSupervisor::with_runner(
            Some(lease.clone()),
            claim(home),
            BackendConfig::from_command_json(home, None)?,
            RunnerMode::Rust,
        )
        .without_child()
        .with_gate(gate.clone());
        let mut status = supervisor.subscribe();
        let control = supervisor.stop_control();
        let fenced = Arc::new(FencedChat {
            pool: pool.clone(),
            preparing: Notify::new(),
            allow_prepare: Notify::new(),
            attempted_streams: Mutex::new(Vec::new()),
            write_failure: Mutex::new(None),
        });
        let probe = Arc::new(ChatProbe {
            fenced: Some(fenced.clone()),
            ..ChatProbe::probe(control.clone())
        });
        let runtime = probe.runtime();
        let (_shutdown, stopped) = watch::channel(false);
        let serving = serve_with_lease(
            supervisor,
            home,
            runtime.clone(),
            stopped,
            Some((lease.clone(), pool)),
        );
        let exercise = async {
            status
                .wait_for(|status| matches!(status, BackendStatus::Stopped))
                .await?;
            assert_answer(
                &send(&runtime, "before-loss").await?,
                "before-loss",
                &fenced,
            );
            let baseline = vec![(SESSION.into(), "before-loss".into())];
            assert_eq!(answers(hub).await?, baseline);

            let waiting = WsConnection {
                id: WsConnectionId::new(1),
                caller: Caller::BreakGlass,
                sender: Arc::new(Frames::default()),
            };
            runtime
                .handle(
                    &waiting,
                    "set_mode",
                    json!({"conversation_id":"waiting-plan","mode":"plan"}),
                )
                .await
                .map_err(|error| anyhow::anyhow!("fixture Plan selection failed: {error:?}"))?;
            let plan = runtime
                .pending_configuration("waiting-plan")
                .context("waiting Plan")?
                .mode;
            assert_eq!(plan.as_deref(), Some("plan"));
            let transition = async {
                tokio::time::timeout(WAIT / 2, fenced.preparing.notified())
                    .await
                    .context("the old request must enter preparation")?;
                let (loss, old_epoch) = {
                    let held = lease.lock_as("read admitted Chat fence").await;
                    (
                        held.loss(),
                        held.fence().context("initial Chat fence")?.epoch,
                    )
                };
                loss.publish();
                tokio::time::timeout(WAIT / 2, gate.entered.notified())
                    .await
                    .context("owner did not reach its next startup gate")?;
                {
                    let steps = probe.steps.lock().unwrap();
                    assert!(
                        steps
                            .iter()
                            .all(|step| !matches!(step, ChatStep::SessionEnd { .. })),
                        "lease loss must not emit SessionEnd: {steps:?}"
                    );
                    let live_provider_ends: Vec<_> = steps
                        .iter()
                        .filter_map(|step| match step {
                            ChatStep::ProviderEnded { session, reason } if session == SESSION => {
                                Some(*reason)
                            }
                            _ => None,
                        })
                        .collect();
                    assert_eq!(
                        live_provider_ends,
                        [TurnEnd::Reset],
                        "lease loss must retire the old live provider once"
                    );
                }
                assert!(runtime.conversation(CONVERSATION).is_none());
                assert!(send(&runtime, "between-fences").await?.iter().any(|frame| {
                    frame["type"] == "error" && frame["message"] == "Chat is shutting down"
                }));
                assert_eq!(answers(hub).await?, baseline);

                status.borrow_and_update();
                gate.allow.notify_one();
                status.changed().await?;
                status
                    .wait_for(|status| matches!(status, BackendStatus::Stopped))
                    .await?;
                let epoch = lease
                    .lock_as("read replacement Chat fence")
                    .await
                    .fence()
                    .context("replacement Chat fence")?
                    .epoch;
                assert!(epoch > old_epoch);
                fenced.allow_prepare.notify_one();
                Ok::<_, anyhow::Error>(())
            };
            let (late, ()) =
                tokio::try_join!(send_to(&runtime, PENDING, "old-preparation"), transition)?;
            assert!(late.iter().all(|frame| frame["type"] != "chat_stream"));
            assert_eq!(answers(hub).await?, baseline);
            assert_eq!(
                runtime
                    .pending_configuration("waiting-plan")
                    .and_then(|config| config.mode),
                plan
            );
            assert_answer(&send(&runtime, "after-loss").await?, "after-loss", &fenced);
            assert_eq!(
                answers(hub).await?,
                [
                    (SESSION.into(), "before-loss".into()),
                    (SESSION.into(), "after-loss".into())
                ]
            );
            assert_eq!(
                *fenced.attempted_streams.lock().unwrap(),
                ["before-loss", "after-loss"]
            );
            commit(&control, http_stop());
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(WAIT, async { tokio::try_join!(serving, exercise) }).await??;
        Ok(())
    })
    .await
}

fn assert_answer(frames: &[Value], request: &str, fenced: &FencedChat) {
    assert!(
        frames.iter().any(|frame| {
            frame["type"] == "chat_stream" && frame["content"] == format!("answer: {request}")
        }),
        "expected streamed answer for {request}: {frames:?}, fixture write error: {:?}",
        fenced.write_failure.lock().unwrap().as_deref(),
    );
}
