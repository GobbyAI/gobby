//! Rows for the lane's summary scheduler (#26913, RED 5165). The agent host's scheduler and the
//! compaction part start the same summary, and that summary keeps the write fence its hook was
//! admitted under. Every wait is bounded and waits on a signal, never on a sleep.

use std::cell::Cell;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, FramePublisher, PublishRefused,
    config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::{StaleAuthority, WriteFence};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::ports::{
    SummaryModel, SummaryModelFailure, SummaryModelPort, SummaryModelRequest,
};
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::event::{HookEventType, SessionSource};
use serde_json::{Map, json};
use tokio::sync::{Notify, Semaphore};
use tokio::time::timeout;
use uuid::Uuid;

use super::*;

const HUB: Uuid = Uuid::from_u128(0x5165_0000_0000_4000_8000_0000_0000_0001);
const PROJECT: Uuid = Uuid::from_u128(0x5165_0000_0000_4000_8000_0000_0000_0002);
const SESSION: Uuid = Uuid::from_u128(0x5165_0000_0000_4000_8000_0000_0000_0003);
const USER: Uuid = Uuid::from_u128(0x5165_0000_0000_4000_8000_0000_0000_0004);
const TOKEN: &str = "summary-scheduler-fixture";
const MARKDOWN: &str = "## Current State\n\nReviewed a synthetic transcript and recorded its outcome.\n\n## Next Steps\n\nContinue from the recorded outcome after compaction.\n";
const BOUND: Duration = Duration::from_secs(5);
const NOT_STORED: &str = "no hook summary was stored";

thread_local! {
    /// The services this thread's rows bind; the lane reads them through a plain `fn`.
    static BOUND_SERVICES: Cell<Option<&'static SessionServices>> = const { Cell::new(None) };
}

fn bound_services() -> Option<&'static SessionServices> {
    BOUND_SERVICES.with(Cell::get)
}

/// The summary model: counts its calls, signals each start, then waits for a release.
struct Model {
    calls: Arc<AtomicUsize>,
    started: Arc<Notify>,
    release: Arc<Semaphore>,
}

impl SummaryModel for Model {
    fn generate(&self, _: SummaryModelRequest) -> BoxFut<'_, Result<String, SummaryModelFailure>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        Box::pin(async move {
            let _permit = self.release.acquire().await;
            Ok(MARKDOWN.to_owned())
        })
    }
}

/// Signals every frame the services publish; a stored summary publishes after its commit.
#[derive(Default)]
struct Published(Notify);

impl FramePublisher for Published {
    fn publish_frames(&self, _: &serde_json::Value, _: Vec<String>) -> Result<(), PublishRefused> {
        self.0.notify_one();
        Ok(())
    }
}

/// The warnings logged on this thread while the guard is held, as message and other fields.
#[derive(Clone, Default)]
struct Warnings {
    seen: Arc<Mutex<Vec<Warning>>>,
    logged: Arc<Notify>,
}

/// One warning: its message and its other fields.
type Warning = (String, Vec<String>);

impl Warnings {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::layer::SubscriberExt as _;
        let warnings = Self::default();
        let subscriber = tracing_subscriber::Registry::default().with(warnings.clone());
        (warnings, tracing::subscriber::set_default(subscriber))
    }

    fn taken(&self) -> Vec<Warning> {
        std::mem::take(&mut *self.seen.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    others: Vec<String>,
}

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.others.push(format!("{}={value:?}", field.name()));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((fields.message, fields.others));
        self.logged.notify_one();
    }
}

/// One row's hub, armed at epoch 1, with the session row, its transcript and bound services.
struct Fixture {
    _database: RunDatabase,
    _home: tempfile::TempDir,
    pool: Arc<Pool>,
    calls: Arc<AtomicUsize>,
    started: Arc<Notify>,
    release: Arc<Semaphore>,
    published: Arc<Published>,
}

impl Fixture {
    /// `released` permits let that many model calls answer without waiting.
    async fn new(database: RunDatabase, released: usize) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let home = directory.path().canonicalize()?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-summary-scheduler-test".into(),
                acquire_timeout: BOUND,
            },
        )?);
        seed(&pool, &home).await?;
        pool.rebind_fence(WriteFence::new(TOKEN, 1));
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Semaphore::new(released));
        let published = Arc::new(Published::default());
        let model = Model {
            calls: Arc::clone(&calls),
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        };
        let services = services(&pool, &home, model, Arc::clone(&published))?;
        BOUND_SERVICES.with(|bound| bound.set(Some(Box::leak(Box::new(services)))));
        Ok(Self {
            _database: database,
            _home: directory,
            pool,
            calls,
            started,
            release,
            published,
        })
    }

    fn summaries() -> Summaries {
        Summaries {
            services: bound_services,
        }
    }

    async fn stored(&self) -> Result<Option<String>> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT summary_markdown FROM sessions WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        Ok(row.get(0))
    }

    async fn model_started(&self) -> Result<()> {
        timeout(BOUND, self.started.notified())
            .await
            .context("the summary model was never called")
    }

    /// The stored summary, read again after each published frame until one is there.
    async fn stored_once_published(&self) -> Result<String> {
        timeout(BOUND, async {
            loop {
                if let Some(markdown) = self.stored().await? {
                    return Ok(markdown);
                }
                self.published.0.notified().await;
            }
        })
        .await
        .context("no summary was stored")?
    }
}

fn target() -> CompactionTarget {
    CompactionTarget {
        id: SESSION,
        scope: HookMutationScope {
            machine_id: HUB,
            project_id: PROJECT,
        },
    }
}

fn event() -> HookEvent {
    HookEvent {
        event_type: HookEventType::PreCompact,
        session_id: SESSION.to_string(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: Some(HUB.to_string()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_string()),
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

fn database() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

fn services(
    pool: &Arc<Pool>,
    home: &Path,
    model: Model,
    published: Arc<Published>,
) -> Result<SessionServices> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(
        TranscriptHost::new(Arc::clone(pool), home.to_path_buf())
            .with_user_home(home.to_path_buf()),
    );
    extensions.insert(SummaryModelPort(Arc::new(model)));
    let context = FamilyContext::new(ContextParts {
        publisher: published,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(pool)),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    SessionServices::from_context(&context).context("summary services")
}

/// The hub's deployment at epoch 1 and one local session with a transcript on disk.
async fn seed(pool: &Pool, home: &Path) -> Result<()> {
    let folder = home.join(".claude/projects");
    fs::create_dir_all(&folder)?;
    fs::write(home.join("machine_id"), HUB.to_string())?;
    let transcript = folder.join(format!("{SESSION}.jsonl"));
    let user = json!({"type": "user", "uuid": "fixture-user", "timestamp": "2026-01-01T00:00:00Z",
        "message": {"role": "user", "content": "Record the outcome of the scheduler fixture."}});
    let assistant = json!({"type": "assistant", "uuid": "fixture-assistant", "timestamp": "2026-01-01T00:00:01Z",
        "message": {"role": "assistant", "content": [{"type": "text", "text": "The synthetic transcript is complete."}]}});
    fs::write(&transcript, format!("{user}\n{assistant}\n"))?;
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'scheduler@example.invalid', 'Fixture', 'unused')",
            &[&USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&HUB, &USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'scheduler-fixture')",
            &[&PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, transcript_path)
             VALUES ($1, $2, $3, 'claude', $4, 'active', $5)",
            &[
                &SESSION,
                &SESSION.to_string(),
                &HUB,
                &PROJECT,
                &transcript.to_str().context("UTF-8 transcript path")?,
            ],
        )
        .await?;
    client
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&TOKEN],
        )
        .await?;
    Ok(())
}

fn run(row: impl AsyncFnOnce(Fixture) -> Result<()>, released: usize) -> Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let fixture = Fixture::new(database, released).await?;
            row(fixture).await
        })
}

/// Row 2 with C3: the agent host's scheduler, inside a captured fence that is never rebound,
/// starts one summary, which calls the model once and stores its markdown.
#[test]
fn the_scheduler_stores_one_summary_under_its_captured_fence() -> Result<()> {
    run(
        async |fixture| {
            let capture = fixture.pool.capture_fence();
            let scheduled = capture
                .scope(async { SummaryScheduler::schedule(&Fixture::summaries(), target()) })
                .await;
            assert_eq!(scheduled, Ok(()), "the scheduler starts the summary");
            fixture.model_started().await?;
            assert_eq!(fixture.stored_once_published().await?, MARKDOWN);
            assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
            Ok(())
        },
        1,
    )
}

#[test]
fn a_late_summary_cannot_replace_the_summary_stored_during_its_model_call() -> Result<()> {
    const WINNER: &str = "## Current State\n\nThe transcript pass stored the winning fixture summary.\n\n## Next Steps\n\nContinue from the winning summary.\n";
    run(
        async |fixture| {
            let (warnings, _logs) = Warnings::capture();
            let capture = fixture.pool.capture_fence();
            capture
                .scope(async { SummaryScheduler::schedule(&Fixture::summaries(), target()) })
                .await?;
            fixture.model_started().await?;
            fixture.pool.get().await?.execute(
                "UPDATE sessions SET summary_markdown = $2, summary_generated_at = now() WHERE id = $1",
                &[&SESSION, &WINNER],
            ).await?;
            fixture.release.add_permits(1);
            timeout(BOUND, warnings.logged.notified()).await?;
            assert_eq!(fixture.stored().await?.as_deref(), Some(WINNER));
            assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                warnings.taken(),
                [(
                    NOT_STORED.to_owned(),
                    vec![format!("session={SESSION}"), "outcome=Refused".to_owned()]
                )]
            );
            Ok(())
        },
        0,
    )
}

/// Row 3: the scheduler answers while the model is still blocked; the hook never waits for the
/// summary.
#[test]
fn the_scheduler_returns_before_the_summary_ends() -> Result<()> {
    run(
        async |fixture| {
            let scheduled = SummaryScheduler::schedule(&Fixture::summaries(), target());
            assert_eq!(
                scheduled,
                Ok(()),
                "the scheduler answers without the summary"
            );
            fixture.model_started().await?;
            assert_eq!(
                fixture.stored().await?,
                None,
                "the summary is still running"
            );
            fixture.release.add_permits(1);
            assert_eq!(fixture.stored_once_published().await?, MARKDOWN);
            Ok(())
        },
        0,
    )
}

/// Row 4 with C2: a summary admitted at epoch 1 whose model call began before the lease moved to
/// epoch 2 is refused at its write for stale authority. Nothing is stored, the lane logs the
/// failed outcome, and the binding the hook captured is the stale one.
#[test]
fn a_summary_admitted_before_a_rebind_is_refused_at_its_write() -> Result<()> {
    run(
        async |fixture| {
            let (warnings, _logs) = Warnings::capture();
            let capture = fixture.pool.capture_fence();
            let event = event();
            capture
                .clone()
                .scope(CompactionSummaries::schedule(
                    &Fixture::summaries(),
                    target(),
                    &event,
                ))
                .await?;
            fixture.model_started().await?;
            fixture
                .pool
                .get()
                .await?
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&TOKEN],
                )
                .await?;
            fixture.pool.rebind_fence(WriteFence::new(TOKEN, 2));
            fixture.release.add_permits(1);
            let logged = timeout(BOUND, warnings.logged.notified()).await.is_ok();
            assert_eq!(
                fixture.stored().await?,
                None,
                "a summary admitted at epoch 1 stores nothing after the lease moved to epoch 2"
            );
            assert!(logged, "the lane logs the refused summary");
            assert_eq!(
                warnings.taken(),
                [(
                    NOT_STORED.to_owned(),
                    vec![format!("session={SESSION}"), "outcome=Failed".to_owned()]
                )]
            );
            assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
            let probe = capture
                .scope(
                    fixture
                        .pool
                        .transaction(None, async |tx| -> Result<(), TransactionError> {
                            tx.execute("SELECT 1", &[]).await?;
                            Ok(())
                        }),
                )
                .await;
            assert!(
                matches!(
                    probe,
                    Err(TransactionError::Stale(StaleAuthority {
                        expected: Some(1),
                        found: Some(2),
                    }))
                ),
                "the binding the hook captured is stale: {probe:?}"
            );
            Ok(())
        },
        0,
    )
}
