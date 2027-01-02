use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::mcp::{ToolContext, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_terminals::family::{RouteLatch, WsRoutes};
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::verified_submit::ComposerState;
use gobby_terminals::write::{Kind, Origin, Step};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use super::*;
use crate::front_door::hook_execution::lanes::Lanes;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::lifecycle::stop::control::StopControl;
use crate::state::TerminalRouteSlot;
use crate::terminal_tools::tests::{CALLER, TARGET, TERMINAL, with_bound_terminal};

const HELD: &str = "fixture input";

use crate::terminal_tools::target_gate::NativeTargetGate;
use gobby_core::mcp::ToolCaller;
use gobby_terminals::leases::Registry;
use gobby_terminals::write::{Coordinator, Runtimes};
use gobby_terminals::write_api::TokenSlot;

fn gate_for(pool: &Arc<Pool>) -> (Arc<NativeTargetGate>, TerminalRouteSlot, Arc<Route>) {
    let (leases, _events) = Registry::new(8);
    let coordinator = Coordinator::new(
        Arc::clone(pool),
        Arc::new(leases),
        Runtimes { native: None },
    );
    let route = Arc::new(Route::new(Arc::new(coordinator), TokenSlot::default()));
    let routes = TerminalRouteSlot::default();
    *routes.write().expect("fixture route") = Some(Arc::clone(&route));
    let gate = NativeTargetGate::new(Arc::clone(pool), Arc::clone(&routes));
    (gate, routes, route)
}

fn verified_session(mut caller: ToolContext) -> Result<ToolContext> {
    caller.caller = Some(ToolCaller::Session {
        session_id: CALLER.into(),
        project_id: caller.project_id.clone().context("fixture project")?,
        user_id: None,
    });
    Ok(caller)
}

struct Fixture {
    _home: tempfile::TempDir,
    _feed: ComposerFeed,
    registration: ToolRegistry,
    gate: Arc<NativeTargetGate>,
    wake: TerminalHandles,
    terminal: Terminal,
    http: axum::Router,
    handles: LaneHandles,
}

#[derive(Clone)]
struct HttpSessions(gobby_sessions::SessionServices);

impl gobby_sessions::SessionsHost for HttpSessions {
    fn session_services(&self) -> Option<gobby_sessions::SessionServices> {
        Some(self.0.clone())
    }

    fn definitions(&self) -> Option<Arc<dyn gobby_sessions::ports::DefinitionCapabilities>> {
        None
    }

    fn presents_recovery_key(&self, _: &axum::http::request::Parts) -> bool {
        false
    }
}

impl Fixture {
    async fn new(pool: Arc<Pool>) -> Result<Self> {
        let home = tempfile::tempdir()?;
        let path = home.path().to_owned();
        let terminal = crate::terminal_tools::terminal_for_session(
            &pool, TARGET, None, "terminal", None, false,
        )
        .await?
        .context("fixture terminal is bound")?;
        let (gate, routes, _route) = gate_for(&pool);
        let sessions =
            crate::front_door::sessions::tools(&pool).with_composer_release(gate.release_port());
        let registration = ToolRegistry::new(vec![Box::new(sessions)])?;
        let mut extensions = Extensions::new();
        extensions.insert_shared(routes);
        extensions.insert_shared(Arc::clone(&gate));
        extensions.insert_shared(Arc::new(gate.release_port()));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let publisher = FamilyContext::unconfigured().publisher();
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::clone(&publisher),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config: config.clone(),
            home: path.clone(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let http = gobby_core::route_family::RouteFamily::<HttpSessions>::router(
            &gobby_sessions::SESSIONS,
        )
        .with_state(HttpSessions(
            gobby_sessions::SessionServices::from_context(&context)
                .context("fixture session services")?,
        ));
        let handles = LaneHandles {
            comms_mirror_read: None,
            attached_speech: None,
            pool: Arc::clone(&pool),
            home: path.clone(),
            user_home: path.clone(),
            hub: terminal.machine_id,
            config,
            publisher,
            worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
            activity: Arc::new(ActivityPulse::default()),
            transcripts: Arc::new(TranscriptHost::new(Arc::clone(&pool), path)),
            tools: Arc::new(NativeToolsSlot::default()),
            status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
            wake: Arc::new(LiveWakeDispatcher::default()),
            recovery: Arc::new(RecoveryJobs::new()),
            stop: StopControl::new().0,
            drain: None,
            coordinator: Arc::new(SessionCoordinator::default()),
            hold_open_interactions: None,
            broker: BroadcastBroker::default(),
            attention: Arc::new(AttentionStore::new(
                pool,
                || (Utc::now(), Instant::now()),
                |_| Box::pin(async {}),
            )),
        };
        let mut feed = None;
        let web_chat = Arc::new(FencedWebChatWake::new(
            Arc::clone(&handles.pool),
            handles.hub,
        ));
        let wake = terminal_handles(&context, &handles, Weak::new(), web_chat, &mut feed)
            .context("wake handles")?;
        assert!(gate.shares_ledger(&wake.ledger));
        {
            let mut ledger = wake.ledger.lock().await;
            ledger.await_subscription();
            ledger.resume_host(gobby_terminals::composer_ledger::HostResume {
                epoch: "fixture-host-epoch",
                seq: 0,
                since: None,
                gap: false,
                composer_floor: Some(0),
                composer_gap: None,
            });
            ledger.record_spawn(TERMINAL, "fixture-host-epoch");
            let _ = ledger.observe_write(
                TERMINAL,
                Origin::Daemon,
                &Step {
                    kind: Kind::Text,
                    payload: HELD.into(),
                    submit: false,
                },
                true,
                1.0,
            );
        }
        Ok(Self {
            _home: home,
            _feed: feed.context("composer feed")?,
            registration,
            gate,
            wake,
            terminal,
            http,
            handles,
        })
    }

    async fn release(&self, caller: ToolContext, session: &str) -> Result<Value> {
        Ok(self
            .registration
            .call(
                "gobby-sessions",
                "release_composer",
                verified_session(caller)?,
                json!({"session_id": session}),
            )
            .await?)
    }

    async fn held_in_release_ledger(&self) -> bool {
        matches!(
            self.wake.ledger.lock().await.read_for_delivery(TERMINAL),
            gobby_terminals::composer_ledger::ComposerRead::Held { text: Some(text), .. } if text == HELD
        )
    }
}

#[test]
fn registered_hook_turns_settle_only_the_owned_bound_composer() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        for mode in [RouteBackend::Proxy, RouteBackend::Native] {
            let fixture = Fixture::new(Arc::clone(&pool)).await?;
            let terminal = &fixture.terminal;
            let ledger = Arc::clone(&fixture.wake.ledger);
            let _ = ledger.lock().await.observe_write(
                TERMINAL,
                Origin::Daemon,
                &Step {
                    kind: Kind::Key,
                    payload: "enter".into(),
                    submit: true,
                },
                true,
                1.0,
            );
            assert_eq!(ledger.lock().await.has_pending_submit(TERMINAL), Some(true));

            let mut extensions = Extensions::new();
            extensions.insert(RouteLatch::new(mode, WsRoutes::Registered)?);
            extensions.insert_shared(TerminalRouteSlot::default());
            extensions.insert(crate::wake_host::NativeComposerLedger(Arc::clone(&ledger)));
            extensions.insert(NativeAttentionHost::new(
                Arc::clone(&pool),
                terminal.machine_id,
                Some(fixture.wake),
                Arc::new(|_| {}),
            ));
            extensions.insert(fixture.handles);
            registered_processor(&mut extensions, &pool).map_err(anyhow::Error::msg)?;
            let lanes = extensions.get::<Lanes>().context("registered hook lanes")?;
            let binding = WakeBinding {
                session: uuid::Uuid::parse_str(TARGET)?,
                scope: HookMutationScope {
                    machine_id: terminal.machine_id,
                    project_id: terminal.project_id,
                },
                source: "codex",
                external_id: "terminal-recipient",
            };
            let other = WakeBinding {
                external_id: "another-recipient",
                ..binding
            };
            let _ = lanes.turns().submitted(other, Utc::now()).await;
            assert_eq!(ledger.lock().await.has_pending_submit(TERMINAL), Some(true));

            lanes.turns().submitted(binding, Utc::now()).await?;
            assert_eq!(
                ledger.lock().await.has_pending_submit(TERMINAL),
                Some(mode == RouteBackend::Proxy)
            );
            assert_eq!(
                extensions
                    .get::<crate::hook_handoff_delivery::Owner>()
                    .is_some(),
                mode == RouteBackend::Native,
                "only the native terminal owner registers handoff delivery"
            );
        }
        Ok(())
    })
}

/// FAIL at RED for the native owner: its linker has no ledger. While the worker owns the ledger,
/// a native one settles nothing, even when it is present.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn only_the_native_owners_linker_settles_submits() -> Result<()> {
    use crate::codex_window_code::{WindowLinker, install::install};

    with_bound_terminal(|pool, _| async move {
        for mode in [RouteBackend::Proxy, RouteBackend::Native] {
            let fixture = Fixture::new(Arc::clone(&pool)).await?;
            let ledger = Arc::clone(&fixture.wake.ledger);
            let mut extensions = Extensions::new();
            extensions.insert(RouteLatch::new(mode, WsRoutes::Registered)?);
            extensions.insert(crate::wake_host::NativeComposerLedger(ledger));
            extensions.insert(fixture.handles);
            install(&mut extensions);
            let linker = extensions
                .get::<Arc<WindowLinker>>()
                .context("the window linker")?;
            assert_eq!(
                linker.settles_submits(),
                mode == RouteBackend::Native,
                "{mode:?}"
            );
        }
        Ok(())
    })
}

#[test]
fn wake_observes_release_of_a_bound_composer() -> Result<()> {
    with_bound_terminal(|pool, caller| async move {
        let fixture = Fixture::new(pool).await?;
        assert!(
            fixture.held_in_release_ledger().await,
            "fixture starts held"
        );
        let before_release = fixture.wake.probe.read(&fixture.terminal).await;
        assert!(
            matches!(&before_release, ComposerState::Draft(text) if text == HELD),
            "the wake probe must see the held fixture in the shared composer ledger"
        );
        assert_eq!(fixture.release(caller, TARGET).await?["success"], true);
        assert!(fixture.gate.shares_ledger(&fixture.wake.ledger));
        assert!(
            matches!(
                fixture.wake.probe.read(&fixture.terminal).await,
                ComposerState::Empty
            ),
            "the wake probe must see the public release in the same composer ledger"
        );
        Ok(())
    })
}

#[test]
fn http_operator_release_uses_the_shared_ledger_and_vetoes_self_release() -> Result<()> {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use gobby_core::admission::{Admission, Caller};
    use tower_service::Service;

    with_bound_terminal(|pool, _| async move {
        let mut fixture = Fixture::new(pool).await?;
        assert!(fixture.held_in_release_ledger().await);
        for (header, expected) in [
            (Some(TARGET), StatusCode::FORBIDDEN),
            (None, StatusCode::OK),
        ] {
            let mut request = Request::post(format!("/api/sessions/{TARGET}/release-composer"))
                .extension(Admission::Admitted(Caller::ApiKey {
                    user_id: "fixture".into(),
                    machine_id: "fixture".into(),
                    key_id: "fixture".into(),
                }));
            if let Some(header) = header {
                request = request.header("x-gobby-session-id", header);
            }
            let reply = fixture
                .http
                .as_service()
                .call(request.body(Body::empty())?)
                .await?;
            assert_eq!(reply.status(), expected);
            assert_eq!(fixture.held_in_release_ledger().await, header.is_some());
        }
        Ok(())
    })
}

#[test]
fn bound_release_fixture_can_observe_a_held_composer() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        let fixture = Fixture::new(pool).await?;
        assert!(
            fixture.held_in_release_ledger().await,
            "fixture starts held"
        );
        assert!(fixture.gate.shares_ledger(&fixture.wake.ledger));
        Ok(())
    })
}

#[test]
fn self_release_leaves_the_bound_composer_held() -> Result<()> {
    with_bound_terminal(|pool, caller| async move {
        let fixture = Fixture::new(pool).await?;
        assert_eq!(
            fixture.release(caller, CALLER).await?["error_code"],
            "self_release"
        );
        assert!(fixture.gate.shares_ledger(&fixture.wake.ledger));
        assert!(
            fixture.held_in_release_ledger().await,
            "refusal preserves held text"
        );
        Ok(())
    })
}

#[cfg(unix)]
mod native_release {
    use super::*;
    use gobby_terminals::composer_ledger::ComposerRead;
    use uuid::Uuid;

    const OTHER_PROJECT: &str = "26000000-0000-4000-8000-000000000099";
    const OTHER_PANE: &str = "26000000-0000-4000-8000-000000000098";

    struct NativeFixture {
        gate: Arc<NativeTargetGate>,
        registry: ToolRegistry,
        ledger: Arc<AsyncMutex<ComposerLedger>>,
        pool: Arc<Pool>,
        route: Arc<Route>,
        routes: TerminalRouteSlot,
        caller: ToolContext,
    }

    impl NativeFixture {
        fn new(pool: Arc<Pool>, caller: ToolContext) -> Result<Self> {
            let caller = verified_session(caller)?;
            let (gate, routes, route) = gate_for(&pool);
            let mut ledger = ComposerLedger::default();
            for pane in [TERMINAL, OTHER_PANE] {
                ledger.record_spawn(pane, "fixture-host-epoch");
                let _ = ledger.observe_write(
                    pane,
                    Origin::Daemon,
                    &Step {
                        kind: Kind::Text,
                        payload: HELD.into(),
                        submit: false,
                    },
                    true,
                    1.0,
                );
            }
            let ledger = Arc::new(AsyncMutex::new(ledger));
            assert!(gate.attach_ledger(Arc::clone(&ledger)));
            let sessions = crate::front_door::sessions::tools(&pool)
                .with_composer_release(gate.release_port());
            let registry = ToolRegistry::new(vec![Box::new(sessions)])?;
            Ok(Self {
                gate,
                registry,
                ledger,
                pool,
                route,
                routes,
                caller,
            })
        }

        async fn release(&self, caller: ToolContext, target: &str) -> Result<Value> {
            Ok(self
                .registry
                .call(
                    "gobby-sessions",
                    "release_composer",
                    caller,
                    json!({"session_id": target}),
                )
                .await?)
        }

        async fn change(&self, sql: &str) -> Result<()> {
            self.pool
                .transaction(None, async |tx| {
                    for statement in sql.split(';') {
                        tx.execute(statement, &[]).await?;
                    }
                    anyhow::Ok(())
                })
                .await?;
            Ok(())
        }

        async fn snapshot(&self) -> Result<Vec<u8>> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("ledger.json");
            self.ledger.lock().await.save(&path)?;
            Ok(std::fs::read(path)?)
        }

        async fn refused(&self, case: &str, caller: ToolContext) -> Result<()> {
            let before = self.snapshot().await?;
            let response = self.release(caller, TARGET).await?;
            let unchanged = self.snapshot().await? == before;
            anyhow::ensure!(
                response["success"] == false && unchanged,
                "{case} success={} unchanged={unchanged}",
                response["success"]
            );
            Ok(())
        }
    }

    #[test]
    fn unavailable_feed_and_route_do_not_release() -> Result<()> {
        with_bound_terminal(|pool, caller| async move {
            let fixture = NativeFixture::new(pool, caller)?;
            fixture.ledger.lock().await.await_subscription();
            fixture
                .refused("awaiting feed", fixture.caller.clone())
                .await?;
            fixture
                .ledger
                .lock()
                .await
                .record_spawn(OTHER_PANE, "replacement-epoch");
            fixture
                .refused("stale epoch", fixture.caller.clone())
                .await?;
            fixture
                .ledger
                .lock()
                .await
                .record_spawn(TERMINAL, "fixture-host-epoch");
            *fixture.routes.write().expect("fixture route") = None;
            fixture
                .refused("missing route", fixture.caller.clone())
                .await?;
            Ok(())
        })
    }

    #[test]
    fn verified_release_clears_only_the_bound_pane() -> Result<()> {
        with_bound_terminal(|pool, caller| async move {
            let fixture = NativeFixture::new(pool, caller)?;
            let response = fixture.release(fixture.caller.clone(), TARGET).await?;
            assert_eq!(response["terminal_id"], TERMINAL);
            let ledger = fixture.ledger.lock().await;
            assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
            assert!(matches!(ledger.read(OTHER_PANE), ComposerRead::Held { .. }));
            Ok(())
        })
    }

    #[test]
    fn verified_release_accepts_a_bound_target_in_another_project() -> Result<()> {
        with_bound_terminal(|pool, caller| async move {
            let fixture = NativeFixture::new(pool, caller)?;
            fixture
                .change(&format!(
                    "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other');
                 UPDATE sessions SET project_id = '{OTHER_PROJECT}' WHERE id = '{TARGET}';
                 UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE id = '{TERMINAL}'"
                ))
                .await?;
            let response = fixture.release(fixture.caller.clone(), TARGET).await?;
            assert_eq!(response["terminal_id"], TERMINAL);
            let ledger = fixture.ledger.lock().await;
            assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
            assert!(matches!(ledger.read(OTHER_PANE), ComposerRead::Held { .. }));
            Ok(())
        })
    }

    #[test]
    fn verified_release_resolves_alias_in_an_explicit_other_project() -> Result<()> {
        with_bound_terminal(|pool, caller| async move {
            let fixture = NativeFixture::new(pool, caller)?;
            fixture
                .change(&format!(
                    "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other');
                 UPDATE sessions SET project_id = '{OTHER_PROJECT}' WHERE id = '{TARGET}';
                 UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE id = '{TERMINAL}'"
                ))
                .await?;
            let mut lookup = fixture.caller.clone();
            lookup.project_id = Some(OTHER_PROJECT.into());
            let response = fixture.release(lookup, "terminal-recipient").await?;
            assert_eq!(response["terminal_id"], TERMINAL);
            let ledger = fixture.ledger.lock().await;
            assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
            assert!(matches!(ledger.read(OTHER_PANE), ComposerRead::Held { .. }));
            Ok(())
        })
    }

    #[test]
    fn verified_agent_can_release_a_target_by_alias() -> Result<()> {
        with_bound_terminal(|pool, caller| async move {
            let fixture = NativeFixture::new(pool, caller)?;
            let mut agent = fixture.caller.clone();
            agent.caller = Some(ToolCaller::Agent {
                session_id: CALLER.into(),
                project_id: agent.project_id.clone().context("fixture project")?,
                user_id: None,
                agent_run_id: None,
            });
            let response = fixture.release(agent, "terminal-recipient").await?;
            assert_eq!(response["terminal_id"], TERMINAL);
            let ledger = fixture.ledger.lock().await;
            assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
            assert!(matches!(ledger.read(OTHER_PANE), ComposerRead::Held { .. }));
            Ok(())
        })
    }

    #[test]
    fn native_release_rejects_unverified_and_mismatched_callers() -> Result<()> {
        with_bound_terminal(|pool, api| async move {
            let fixture = NativeFixture::new(pool, api.clone())?;
            let mut browser = api.clone();
            browser.caller = Some(ToolCaller::Browser {
                user_id: "fixture".into(),
            });
            let mut missing = fixture.caller.clone();
            missing.caller = None;
            let mut mismatch = fixture.caller.clone();
            mismatch.session_id = Some(OTHER_PANE.into());
            let mut foreign = fixture.caller.clone();
            foreign.caller = Some(ToolCaller::Agent {
                session_id: CALLER.into(),
                project_id: OTHER_PROJECT.into(),
                user_id: None,
                agent_run_id: None,
            });
            foreign.project_id = Some(OTHER_PROJECT.into());
            let mut unbound = fixture.caller.clone();
            unbound.session_id = None;
            let mut failures = Vec::new();
            for (case, caller) in [
                ("API key", api),
                ("browser", browser),
                ("missing caller", missing),
                ("mismatched dispatch", mismatch),
                ("foreign claim", foreign),
                ("unbound dispatch", unbound),
            ] {
                let row = NativeFixture::new(Arc::clone(&fixture.pool), fixture.caller.clone())?;
                if let Err(error) = row.refused(case, caller).await {
                    failures.push(error.to_string());
                }
            }
            anyhow::ensure!(failures.is_empty(), "{}", failures.join(", "));
            Ok(())
        })
    }

    #[test]
    fn native_release_refuses_stale_and_foreign_rows() -> Result<()> {
        let mut failures = Vec::new();
        for (case, sql) in [
            (
                "stale caller",
                format!("UPDATE sessions SET status = 'expired' WHERE id = '{CALLER}'"),
            ),
            (
                "stale target",
                format!("UPDATE sessions SET status = 'expired' WHERE id = '{TARGET}'"),
            ),
            (
                "inactive caller",
                format!("UPDATE sessions SET status = 'stopped' WHERE id = '{CALLER}'"),
            ),
            (
                "inactive target",
                format!("UPDATE sessions SET status = 'stopped' WHERE id = '{TARGET}'"),
            ),
            (
                "foreign caller",
                format!(
                    "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other'); UPDATE sessions SET project_id = '{OTHER_PROJECT}' WHERE id = '{CALLER}'"
                ),
            ),
            (
                "foreign target",
                format!(
                    "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other'); UPDATE sessions SET project_id = '{OTHER_PROJECT}' WHERE id = '{TARGET}'"
                ),
            ),
            (
                "foreign terminal",
                format!(
                    "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other'); UPDATE terminals SET project_id = '{OTHER_PROJECT}' WHERE id = '{TERMINAL}'"
                ),
            ),
            (
                "context only",
                format!(
                    "UPDATE terminals SET session_id = NULL WHERE id = '{TERMINAL}'; UPDATE sessions SET terminal_context = '{{\"gobby_terminal_id\":\"{TERMINAL}\"}}' WHERE id = '{TARGET}'"
                ),
            ),
        ] {
            let result = with_bound_terminal(|pool, caller| async move {
                let fixture = NativeFixture::new(pool, caller)?;
                fixture.change(&sql).await?;
                fixture.refused(case, fixture.caller.clone()).await
            });
            if let Err(error) = result {
                failures.push(error.to_string());
            }
        }
        anyhow::ensure!(failures.is_empty(), "{}", failures.join(", "));
        Ok(())
    }

    #[test]
    fn native_release_rechecks_the_binding_after_waiting_for_the_writer() -> Result<()> {
        with_bound_terminal(|pool, caller| async move {
            let fixture = NativeFixture::new(pool, caller)?;
            let hold = fixture
                .route
                .coordinator()
                .lock_verified_submit(Uuid::parse_str(TERMINAL)?)
                .await;
            let before = fixture.snapshot().await?;
            let call = fixture.release(fixture.caller.clone(), TARGET);
            tokio::pin!(call);
            tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    _ = &mut call => anyhow::bail!("release bypassed the writer lock"),
                    () = fixture.gate.writer_waiting.notified() => Ok(()),
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("writer lock was never pending"))??;
            fixture
                .change(&format!(
                    "UPDATE terminals SET host_epoch = 'replacement' WHERE id = '{TERMINAL}'"
                ))
                .await?;
            drop(hold);
            assert_eq!(call.await?["success"], false);
            assert!(fixture.snapshot().await? == before);
            Ok(())
        })
    }
}
