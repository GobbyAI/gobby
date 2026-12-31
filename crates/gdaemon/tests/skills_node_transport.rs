use anyhow::{Context, Result};
use gobby_daemon::node_commands::round_trip_json;
use serde_json::Value;

#[test]
fn skills_wire_round_trips_correlated_commands_and_replies() -> Result<()> {
    let fixtures = include_str!("fixtures/node_commands/skills.jsonl");
    assert!(!fixtures.is_empty());
    for wire in fixtures.lines() {
        let frame: Value = serde_json::from_str(wire)?;
        let kind = frame["type"].as_str().context("fixture frame type")?;
        let encoded = round_trip_json(kind, wire).with_context(|| format!("decode {wire}"))?;
        assert_eq!(encoded, wire);
    }
    Ok(())
}

#[cfg(unix)]
mod channel {
    use std::{
        fs,
        path::PathBuf,
        sync::Arc,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use anyhow::{Context, Result};
    use futures_util::{SinkExt, StreamExt, future::BoxFuture};
    use gobby_daemon::{
        node_commands::{
            CONTRACT_VERSION, CommandTag, ReplyFrame, ReplyResult,
            skills::{
                CheckoutId, SkillsCancelCommand, SkillsCancelName, SkillsCancelPayload,
                SkillsLocalCommand, SkillsLocalName, SkillsLocalPayload, SkillsLocalResult,
                SkillsOperation, SkillsScope,
            },
        },
        nodes::{
            agents::{NodeAgents, launch::LaunchContext, sandbox::runtime::SrtInstallation},
            channel::{ChannelTiming, serve_channel_with_skills},
            registry::Registry,
            skills::{
                SelectedCheckout, SkillsEffect, SkillsEffectFailure, SkillsRequestError,
                request_local,
            },
        },
    };
    use serde::Serialize;
    use serde_json::{Value, json};
    use tokio::{
        io::DuplexStream,
        sync::{Notify, mpsc, watch},
        task::JoinHandle,
        time::timeout,
    };
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::{Message, protocol::Role},
    };
    use uuid::Uuid;

    const WAIT: Duration = Duration::from_secs(20);

    struct ProbeEffect {
        entered: mpsc::UnboundedSender<SelectedCheckout>,
        cancellation_seen: Arc<Notify>,
        finish_cleanup: Arc<Notify>,
        hold: bool,
    }

    impl SkillsEffect for ProbeEffect {
        fn execute(
            &self,
            checkout: SelectedCheckout,
            operation: SkillsOperation,
            mut cancelled: watch::Receiver<bool>,
        ) -> BoxFuture<'static, Result<SkillsLocalResult, SkillsEffectFailure>> {
            let entered = self.entered.clone();
            let cancellation_seen = self.cancellation_seen.clone();
            let finish_cleanup = self.finish_cleanup.clone();
            let hold = self.hold;
            Box::pin(async move {
                assert!(matches!(operation, SkillsOperation::WriteDocument { .. }));
                assert!(!*cancelled.borrow());
                entered
                    .send(checkout)
                    .expect("test waiting on effect admission");
                if hold {
                    cancelled
                        .wait_for(|value| *value)
                        .await
                        .expect("cancellation owner");
                    cancellation_seen.notify_one();
                    finish_cleanup.notified().await;
                }
                Ok(SkillsLocalResult::Written)
            })
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        checkout: PathBuf,
        scope: SkillsScope,
        peer: WebSocketStream<DuplexStream>,
        worker: JoinHandle<()>,
        shutdown: watch::Sender<bool>,
        entered: mpsc::UnboundedReceiver<SelectedCheckout>,
        effect: Arc<ProbeEffect>,
    }

    impl Fixture {
        async fn start(hold: bool) -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let checkout = temp.path().canonicalize()?.join("checkout");
            let home = temp.path().join("node-home");
            fs::create_dir_all(checkout.join(".gobby"))?;
            let project_id = Uuid::new_v4();
            fs::write(
                checkout.join(".gobby/project.json"),
                json!({"id": project_id}).to_string(),
            )?;
            let scope = SkillsScope {
                machine_id: Uuid::new_v4(),
                project_id,
                checkout_id: CheckoutId::for_checkout(project_id, &checkout)
                    .context("checkout selector")?,
            };
            let agents = Arc::new(NodeAgents::open(&home)?);
            agents
                .registered
                .lock()
                .await
                .insert(checkout.clone(), project_id);
            let launch = Arc::new(LaunchContext {
                installation: SrtInstallation {
                    root: PathBuf::new(),
                    node: PathBuf::new(),
                    runner: PathBuf::new(),
                },
                front_door_url: String::new(),
                home,
                path_env: String::new(),
                ambient: Default::default(),
                cache_env: Default::default(),
                daemon_port: 0,
                websocket_port: 0,
                platform: std::env::consts::OS.into(),
            });
            let (entered_tx, entered) = mpsc::unbounded_channel();
            let effect = Arc::new(ProbeEffect {
                entered: entered_tx,
                cancellation_seen: Arc::new(Notify::new()),
                finish_cleanup: Arc::new(Notify::new()),
                hold,
            });
            let (peer, server) = tokio::io::duplex(8 * 1024);
            let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let peer = WebSocketStream::from_raw_socket(peer, Role::Client, None).await;
            let (shutdown, stop) = watch::channel(false);
            let worker = tokio::spawn(serve_channel_with_skills(
                server,
                agents,
                launch,
                ChannelTiming::default(),
                scope.machine_id,
                effect.clone(),
                stop,
            ));
            Ok(Self {
                _temp: temp,
                checkout,
                scope,
                peer,
                worker,
                shutdown,
                entered,
                effect,
            })
        }

        async fn send(&mut self, frame: &impl Serialize) -> Result<()> {
            self.peer
                .send(Message::Text(serde_json::to_string(frame)?.into()))
                .await?;
            Ok(())
        }

        async fn reply(&mut self) -> Result<Value> {
            let text = timeout(WAIT, async {
                loop {
                    match self.peer.next().await.context("node channel closed")?? {
                        Message::Text(text) => return Ok::<_, anyhow::Error>(text),
                        Message::Close(_) => anyhow::bail!("node channel closed"),
                        _ => {}
                    }
                }
            })
            .await??;
            Ok(serde_json::from_str(&text)?)
        }

        async fn admitted(&mut self) -> Result<()> {
            let checkout = timeout(WAIT, self.entered.recv())
                .await?
                .context("effect admission")?;
            assert_eq!(checkout.project_id, self.scope.project_id);
            assert_eq!(checkout.root, self.checkout);
            Ok(())
        }
    }

    fn write() -> SkillsOperation {
        SkillsOperation::WriteDocument {
            relative_path: "skills/example/SKILL.md".into(),
            document: vec![97],
        }
    }

    fn local(scope: SkillsScope) -> Result<SkillsLocalCommand> {
        let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        Ok(SkillsLocalCommand {
            frame_type: CommandTag,
            v: CONTRACT_VERSION,
            request_id: Uuid::new_v4(),
            command: SkillsLocalName,
            payload: SkillsLocalPayload {
                scope,
                deadline_unix_ms: now + 10_000,
                max_run_ms: 10_000,
                operation: write(),
            },
        })
    }

    fn cancel(scope: SkillsScope, original_request_id: Uuid) -> SkillsCancelCommand {
        SkillsCancelCommand {
            frame_type: CommandTag,
            v: CONTRACT_VERSION,
            request_id: Uuid::new_v4(),
            command: SkillsCancelName,
            payload: SkillsCancelPayload {
                scope,
                original_request_id,
            },
        }
    }

    fn refusal(reply: &Value, request_id: Uuid, code: &str, stage: &str) {
        assert_eq!(reply["request_id"], request_id.to_string());
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], code);
        assert_eq!(reply["error"]["stage"], stage);
    }

    fn acknowledged(reply: &Value, request_id: Uuid) -> Result<()> {
        let ReplyFrame::Ok(reply) = serde_json::from_value(reply.clone())? else {
            anyhow::bail!("cancel acknowledgement expected");
        };
        assert_eq!(reply.request_id, request_id.to_string());
        assert!(matches!(reply.result, ReplyResult::SkillsCancel(_)));
        Ok(())
    }

    #[tokio::test]
    async fn selected_checkout_returns_one_typed_reply() -> Result<()> {
        let mut fixture = Fixture::start(false).await?;
        let original = local(fixture.scope.clone())?;
        fixture.send(&original).await?;
        fixture.admitted().await?;
        let reply = fixture.reply().await?;
        let ReplyFrame::Ok(reply) = serde_json::from_value(reply)? else {
            anyhow::bail!("expected a typed success from the selected checkout");
        };
        assert_eq!(reply.request_id, original.request_id.to_string());
        assert_eq!(
            reply.result,
            ReplyResult::SkillsLocal(SkillsLocalResult::Written)
        );
        fixture.shutdown.send(true)?;
        timeout(WAIT, fixture.worker).await??;
        Ok(())
    }

    #[tokio::test]
    async fn refuses_unselected_scope_expiry_and_unadvertised_capability() -> Result<()> {
        let mut fixture = Fixture::start(true).await?;
        let registry = Registry::default();
        let (connection, _close, mut commands) = registry.register(fixture.scope.machine_id);
        assert!(registry.mark_live(fixture.scope.machine_id, connection));
        assert!(matches!(
            request_local(
                &registry,
                fixture.scope.clone(),
                write(),
                WAIT,
                fixture.shutdown.subscribe()
            )
            .await,
            Err(SkillsRequestError::Unavailable)
        ));
        // No outbound command entered the channel: its recv poll remains pending.
        assert!(futures_util::poll!(std::pin::pin!(commands.recv())).is_pending());

        let mut wrong_machine = local(fixture.scope.clone())?;
        wrong_machine.payload.scope.machine_id = Uuid::new_v4();
        fixture.send(&wrong_machine).await?;
        refusal(
            &fixture.reply().await?,
            wrong_machine.request_id,
            "scope_mismatch",
            "none",
        );

        let mut wrong_project = local(fixture.scope.clone())?;
        let other_project = Uuid::new_v4();
        wrong_project.payload.scope.project_id = other_project;
        wrong_project.payload.scope.checkout_id =
            CheckoutId::for_checkout(other_project, &fixture.checkout)
                .context("foreign project selector")?;
        fixture.send(&wrong_project).await?;
        refusal(
            &fixture.reply().await?,
            wrong_project.request_id,
            "scope_mismatch",
            "none",
        );

        let mut unknown_checkout = local(fixture.scope.clone())?;
        unknown_checkout.payload.scope.checkout_id = CheckoutId::for_checkout(
            fixture.scope.project_id,
            &fixture.checkout.join("elsewhere"),
        )
        .context("unknown checkout selector")?;
        fixture.send(&unknown_checkout).await?;
        refusal(
            &fixture.reply().await?,
            unknown_checkout.request_id,
            "scope_mismatch",
            "none",
        );

        let mut expired = local(fixture.scope.clone())?;
        expired.payload.deadline_unix_ms = 1;
        fixture.send(&expired).await?;
        refusal(
            &fixture.reply().await?,
            expired.request_id,
            "timeout",
            "none",
        );
        assert!(matches!(
            fixture.entered.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        fixture.shutdown.send(true)?;
        timeout(WAIT, fixture.worker).await??;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_cancel_waits_for_owned_cleanup_and_preserves_correlation() -> Result<()> {
        let mut fixture = Fixture::start(true).await?;
        let original = local(fixture.scope.clone())?;
        fixture.send(&original).await?;
        fixture.admitted().await?;

        let mut foreign = cancel(fixture.scope.clone(), original.request_id);
        foreign.payload.scope.project_id = Uuid::new_v4();
        fixture.send(&foreign).await?;
        refusal(
            &fixture.reply().await?,
            foreign.request_id,
            "scope_mismatch",
            "none",
        );

        let real = cancel(fixture.scope.clone(), original.request_id);
        fixture.send(&real).await?;
        timeout(WAIT, fixture.effect.cancellation_seen.notified()).await?;
        let unrelated = cancel(fixture.scope.clone(), Uuid::new_v4());
        fixture.send(&unrelated).await?;
        // An unrelated cancellation can finish while the original still owns cleanup.
        acknowledged(&fixture.reply().await?, unrelated.request_id)?;

        fixture.effect.finish_cleanup.notify_one();
        refusal(
            &fixture.reply().await?,
            original.request_id,
            "cancelled",
            "partial",
        );
        acknowledged(&fixture.reply().await?, real.request_id)?;
        let repeated = cancel(fixture.scope.clone(), original.request_id);
        fixture.send(&repeated).await?;
        acknowledged(&fixture.reply().await?, repeated.request_id)?;
        fixture.shutdown.send(true)?;
        timeout(WAIT, fixture.worker).await??;
        Ok(())
    }

    #[tokio::test]
    async fn reserved_correlations_suppress_competing_replies_until_sent() -> Result<()> {
        let mut fixture = Fixture::start(true).await?;
        let original = local(fixture.scope.clone())?;
        fixture.send(&original).await?;
        fixture.admitted().await?;

        let mut malformed = serde_json::to_value(&original)?;
        malformed["payload"]["operation"] = json!({});
        fixture.send(&malformed).await?;
        let mut wrong_machine = original.clone();
        wrong_machine.payload.scope.machine_id = Uuid::new_v4();
        fixture.send(&wrong_machine).await?;
        let mut refused_path = original.clone();
        refused_path.payload.operation = SkillsOperation::ReadSnapshot {
            relative_root: "../other-checkout".into(),
        };
        fixture.send(&refused_path).await?;
        fixture
            .send(&json!({
                "type": "command", "v": CONTRACT_VERSION, "request_id": original.request_id,
                "command": "agent.cancel", "payload": {},
            }))
            .await?;
        let barrier = cancel(fixture.scope.clone(), Uuid::new_v4());
        fixture.send(&barrier).await?;
        acknowledged(&fixture.reply().await?, barrier.request_id)?;

        let cancelling = cancel(fixture.scope.clone(), original.request_id);
        fixture.send(&cancelling).await?;
        timeout(WAIT, fixture.effect.cancellation_seen.notified()).await?;
        let mut reused = original.clone();
        reused.request_id = cancelling.request_id;
        fixture.send(&reused).await?;
        let mut malformed_control = serde_json::to_value(&cancelling)?;
        malformed_control["payload"]["original_request_id"] = Value::Null;
        fixture.send(&malformed_control).await?;
        fixture.send(&cancelling).await?;
        let barrier = cancel(fixture.scope.clone(), Uuid::new_v4());
        fixture.send(&barrier).await?;
        acknowledged(&fixture.reply().await?, barrier.request_id)?;
        assert!(matches!(
            fixture.entered.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        fixture.effect.finish_cleanup.notify_one();
        refusal(
            &fixture.reply().await?,
            original.request_id,
            "cancelled",
            "partial",
        );
        acknowledged(&fixture.reply().await?, cancelling.request_id)?;
        // The ACK has been sent, so this sequential request can reuse its ID.
        fixture.send(&cancelling).await?;
        acknowledged(&fixture.reply().await?, cancelling.request_id)?;
        fixture.shutdown.send(true)?;
        timeout(WAIT, fixture.worker).await??;
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_cancels_and_drains_before_channel_returns() -> Result<()> {
        let mut fixture = Fixture::start(true).await?;
        let original = local(fixture.scope.clone())?;
        fixture.send(&original).await?;
        fixture.admitted().await?;
        drop(fixture.peer);
        timeout(WAIT, fixture.effect.cancellation_seen.notified()).await?;
        assert!(!fixture.worker.is_finished());
        fixture.effect.finish_cleanup.notify_one();
        timeout(WAIT, fixture.worker).await??;
        Ok(())
    }

    #[tokio::test]
    async fn node_deadline_cancels_a_held_effect_before_terminal_reply() -> Result<()> {
        let mut fixture = Fixture::start(true).await?;
        let original = local(fixture.scope.clone())?;
        fixture.send(&original).await?;
        fixture.admitted().await?;
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(original.payload.max_run_ms)).await;
        timeout(WAIT, fixture.effect.cancellation_seen.notified()).await?;
        let unrelated = cancel(fixture.scope.clone(), Uuid::new_v4());
        fixture.send(&unrelated).await?;
        acknowledged(&fixture.reply().await?, unrelated.request_id)?;
        fixture.effect.finish_cleanup.notify_one();
        refusal(
            &fixture.reply().await?,
            original.request_id,
            "timeout",
            "partial",
        );
        fixture.shutdown.send(true)?;
        timeout(WAIT, fixture.worker).await??;
        Ok(())
    }
}
