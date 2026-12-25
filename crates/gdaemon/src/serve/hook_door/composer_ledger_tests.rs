use crate::wake_host::LedgerProbe;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::mcp::{ToolContext, ToolRegistry};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::composer::{ComposerRelease, ComposerReleasePort};
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::verified_submit::{ComposerProbe, ComposerState};
use gobby_terminals::write::{Kind, Origin, Step};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use super::*;
use crate::lifecycle::stop::control::StopControl;
use crate::state::TerminalRouteSlot;
use crate::terminal_tools::tests::{CALLER, TARGET, TERMINAL, with_bound_terminal};

const HELD: &str = "fixture input";

struct BoundRelease {
    ledger: Arc<AsyncMutex<ComposerLedger>>,
    calls: AtomicUsize,
}

impl ComposerRelease for BoundRelease {
    fn release<'a>(
        &'a self,
        session_id: &'a str,
        _caller_session_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, DomainError>> {
        Box::pin(async move {
            if session_id != TARGET {
                return Err(DomainError::new(
                    DomainErrorClass::Missing,
                    "fixture target unavailable",
                ));
            }
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.ledger.lock().await.release(TERMINAL);
            Ok(TERMINAL.to_owned())
        })
    }
}

struct Fixture {
    _home: tempfile::TempDir,
    _feed: ComposerFeed,
    registration: ToolRegistry,
    release: Arc<BoundRelease>,
    wake: TerminalHandles,
    terminal: Terminal,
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
        let mut ledger = ComposerLedger::default();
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
        let ledger = Arc::new(AsyncMutex::new(ledger));
        let release = Arc::new(BoundRelease {
            ledger: Arc::clone(&ledger),
            calls: AtomicUsize::new(0),
        });
        let sessions = crate::front_door::sessions::tools(&pool)
            .with_composer_release(ComposerReleasePort(release.clone()));
        let registration = ToolRegistry::new(vec![Box::new(sessions)])?;
        let mut extensions = Extensions::new();
        extensions.insert_shared(TerminalRouteSlot::default());
        extensions.insert_shared(ledger);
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
        let handles = LaneHandles {
            comms_mirror_read: None,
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
        let wake = terminal_handles(&context, &handles, Weak::new(), &mut feed)
            .context("wake handles")?;
        Ok(Self {
            _home: home,
            _feed: feed.context("composer feed")?,
            registration,
            release,
            wake,
            terminal,
        })
    }

    async fn release(&self, caller: ToolContext, session: &str) -> Result<Value> {
        Ok(self
            .registration
            .call(
                "gobby-sessions",
                "release_composer",
                caller,
                json!({"session_id": session}),
            )
            .await?)
    }

    async fn held_in_release_ledger(&self) -> bool {
        matches!(
            LedgerProbe(Arc::clone(&self.release.ledger)).read(&self.terminal).await,
            ComposerState::Draft(text) if text == HELD
        )
    }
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
        assert_eq!(fixture.release.calls.load(Ordering::Relaxed), 1);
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
fn bound_release_fixture_can_observe_a_held_composer() -> Result<()> {
    with_bound_terminal(|pool, _| async move {
        let fixture = Fixture::new(pool).await?;
        assert!(
            fixture.held_in_release_ledger().await,
            "fixture starts held"
        );
        assert_eq!(fixture.release.calls.load(Ordering::Relaxed), 0);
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
        assert_eq!(fixture.release.calls.load(Ordering::Relaxed), 0);
        assert!(
            fixture.held_in_release_ledger().await,
            "refusal preserves held text"
        );
        Ok(())
    })
}
