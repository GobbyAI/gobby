use std::{fs, sync::atomic::AtomicUsize};

use anyhow::{Context, Result};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_sessions::{
    SessionServices,
    hook_rows::HookMutationScope,
    hook_summary::HookSummaryOutcome,
    ports::{SummaryModel, SummaryModelFailure, SummaryModelPort, SummaryModelRequest},
    transcript_service::TranscriptHost,
};
use tokio::task::JoinHandle;

use super::*;
use crate::{
    hook_summary::schedule_hook_summary,
    websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher},
};

const MARKDOWN: &str = "## Current State\n\nReviewed a synthetic transcript and recorded its outcome.\n\n## Next Steps\n\nContinue from the recorded outcome after compaction.\n";
const CASES: [(Uuid, HookEventType, &str, &str); 3] = [
    (
        Uuid::from_u128(207),
        HookEventType::PreCompact,
        "trigger",
        "manual",
    ),
    (
        Uuid::from_u128(208),
        HookEventType::BeforeAgent,
        "prompt",
        "  /CLEAR  ",
    ),
    (
        Uuid::from_u128(209),
        HookEventType::BeforeAgent,
        "prompt",
        "/exit",
    ),
];

#[derive(Default)]
struct SummaryModelDouble(Arc<AtomicUsize>);

impl SummaryModel for SummaryModelDouble {
    fn generate(&self, _: SummaryModelRequest) -> BoxFut<'_, Result<String, SummaryModelFailure>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(MARKDOWN.to_owned()) })
    }
}

struct SummaryHandlers<'a> {
    fixture: &'a Fixture,
    sessions: SessionServices,
    admitted_scope: HookMutationScope,
    jobs: Mutex<Vec<JoinHandle<HookSummaryOutcome>>>,
}

impl HookHandlers for SummaryHandlers<'_> {
    fn has_handler(&self, event: HookEventType) -> bool {
        event == HookEventType::PreCompact || self.fixture.has_handler(event)
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.fixture.handle_session_start(event)
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        self.fixture.handle_session_end(event)
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            // Preparation has replaced the incoming hint with the bound session ID.
            if let Some(session_id) = event
                .metadata
                .get("_platform_session_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| Uuid::try_parse(id).ok())
                && let Some(job) =
                    schedule_hook_summary(&self.sessions, event, session_id, self.admitted_scope)
            {
                self.jobs.lock().unwrap().push(job);
            }
            self.fixture.handle_event(event).await
        })
    }
}

fn summary_services(
    pool: &Arc<Pool>,
    home: &Path,
    model: SummaryModelDouble,
) -> Result<SessionServices> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(
        TranscriptHost::new(Arc::clone(pool), home.to_path_buf())
            .with_user_home(home.to_path_buf()),
    );
    extensions.insert(SummaryModelPort(Arc::new(model)));
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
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

async fn seed_transcripts(pool: &Pool, home: &Path) -> Result<()> {
    let folder = home.join(".claude/projects");
    fs::create_dir_all(&folder)?;
    fs::write(home.join("machine_id"), HUB.to_string())?;
    let client = pool.get().await?;
    for (session, _, _, _) in CASES {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
             VALUES ($1, $2, $3, 'claude', $4, 'active')",
                &[&session, &session.to_string(), &HUB, &PROJECT],
            )
            .await?;
    }
    for session in CASES
        .map(|case| case.0)
        .into_iter()
        .chain([LOCAL_SESSION, FOREIGN_SESSION])
    {
        let path = folder.join(format!("{session}.jsonl"));
        let user = json!({"type": "user", "uuid": "fixture-user", "timestamp": "2026-01-01T00:00:00Z",
            "message": {"role": "user", "content": "Record the outcome of the hook fixture."}});
        let assistant = json!({"type": "assistant", "uuid": "fixture-assistant", "timestamp": "2026-01-01T00:00:01Z",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "The synthetic transcript is complete."}]}});
        fs::write(&path, format!("{user}\n{assistant}\n"))?;
        client
            .execute(
                "UPDATE sessions SET transcript_path = $2 WHERE id = $1",
                &[&session, &path.to_str().context("UTF-8 transcript path")?],
            )
            .await?;
    }
    Ok(())
}

#[test]
fn dormant_dispatch_schedules_summary_at_admitted_boundaries() -> Result<()> {
    let database = database()?;
    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let pool = Arc::new(Pool::build(database.url(), PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-hook-summary-test".into(),
            acquire_timeout: Duration::from_secs(5),
        })?);
        seed(&pool).await?;
        seed_transcripts(&pool, &home).await?;
        let model = SummaryModelDouble::default();
        let calls = Arc::clone(&model.0);
        let fixture = Arc::new(Fixture::default());
        let fixture_scope = HookMutationScope { machine_id: HUB, project_id: PROJECT };
        let handlers = SummaryHandlers {
            fixture: &fixture,
            sessions: summary_services(&pool, &home, model)?,
            admitted_scope: fixture_scope,
            jobs: Mutex::default(),
        };
        assert_eq!(
            handlers.sessions.generate_hook_summary(LOCAL_SESSION, fixture_scope).await,
            HookSummaryOutcome::Stored,
            "the injected model and transcript host must be usable before testing hook dispatch",
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let driver = NativeRuleDriver::new(
            HubRuleSource::new(Arc::clone(&pool)),
            OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
            hook_definition_reads(Arc::clone(&pool)),
            fixture.clone(),
        );
        let status: StatusSink = Arc::new(|_| {});
        let rows = HookRows::new(&pool, &status, None, HUB);
        let coordinator = SessionCoordinator::default();
        let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
        let worker: WorkerOps = WorkerOps::new(worker_rx);
        let composition = HookDispatchComposition {
            mcp_registry: None,
            pool: &pool,
            rows: &rows,
            coordinator: &coordinator,
            hub_machine: HUB,
            project: PassProject::Project(PROJECT),
            worker: &worker,
            remaining_preparation: fixture.as_ref(),
            receipt_inbox: None,
            terminal: fixture.as_ref(),
            refs: None,
            project_reads: fixture.as_ref(),
            health: fixture.as_ref(),
            transcript: &UnboundCompactionReader,
            deferred: &UnboundDeferredMaterialization,
            handlers: &handlers,
            rules: &driver,
            observers: fixture.as_ref(),
            webhooks: fixture.as_ref(),
        };
        let mut ordinary = event(LOCAL_SESSION);
        ordinary.data.insert("prompt".into(), json!("/clear later"));
        let response = deliver_event(&composition, &mut HookManager::default(), &mut ordinary).await?;
        assert_eq!(response.reason.as_deref(), Some("handled fixture delivery"));
        let mut foreign = event(FOREIGN_SESSION);
        foreign.data.insert("prompt".into(), json!("/clear"));
        assert!(matches!(
            deliver_event(&composition, &mut HookManager::default(), &mut foreign).await,
            Err(DispatchError::CallerScopeRefused)
        ));
        assert!(handlers.jobs.lock().unwrap().is_empty(), "controls schedule no summary");

        for (session, kind, key, value) in CASES {
            let mut boundary = event(session);
            boundary.event_type = kind;
            boundary.data.insert(key.into(), json!(value));
            let response = deliver_event(&composition, &mut HookManager::default(), &mut boundary).await?;
            assert_eq!(response.decision, HookDecision::Allow, "{kind:?} {value}");
            assert_eq!(response.reason.as_deref(), Some("handled fixture delivery"), "{kind:?} {value}");
        }
        let jobs = std::mem::take(&mut *handlers.jobs.lock().unwrap());
        assert_eq!(jobs.len(), CASES.len(), "each admitted summary boundary should schedule one job");
        for job in jobs {
            assert_eq!(tokio::time::timeout(Duration::from_secs(5), job).await??, HookSummaryOutcome::Stored);
        }
        assert_eq!(calls.load(Ordering::Relaxed), CASES.len() + 1);
        let client = pool.get().await?;
        for (session, _, _, _) in CASES {
            let row = client.query_one("SELECT summary_markdown, status FROM sessions WHERE id = $1", &[&session]).await?;
            assert_eq!(row.get::<_, Option<String>>(0).as_deref(), Some(MARKDOWN));
            assert_eq!(row.get::<_, String>(1), "active");
        }
        Ok(())
    })
}
