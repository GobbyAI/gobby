use std::{io::Write, sync::atomic::AtomicUsize};

use gobby_ingress::pipeline::compaction::SessionTranscriptReader;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use time::format_description::well_known::Rfc3339;

use super::*;

struct PostCompactHandlers<'a> {
    fixture: &'a Fixture,
    calls: AtomicUsize,
}

impl HookHandlers for PostCompactHandlers<'_> {
    fn has_handler(&self, event: HookEventType) -> bool {
        event == HookEventType::PostCompact || self.fixture.has_handler(event)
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
        if event.event_type == HookEventType::PostCompact {
            assert_eq!(
                event.metadata.get("_compaction_settled"),
                Some(&json!(true))
            );
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
        self.fixture.handle_event(event)
    }
}

async fn deliver_at(
    composition: &HookDispatchComposition<'_>,
    manager: &mut HookManager,
    event: &mut HookEvent,
    received_at: OffsetDateTime,
) -> Result<HookResponse, DispatchError> {
    composition
        .dispatch(
            manager,
            AdmittedDelivery {
                event,
                receipt_delivery_id: None,
                scope: EpochScope::Local,
                caller: Some(HookCallerScope::Project {
                    caller_project: PROJECT,
                    admitted_project: Some(PROJECT),
                }),
                received_at,
                deadline: Instant::now() + Duration::from_secs(5),
                admission: &mut Release,
            },
        )
        .await
}

async fn marker_time(pool: &Pool) -> anyhow::Result<Option<OffsetDateTime>> {
    let marker: Option<String> = pool
        .get()
        .await?
        .query_one(
            "SELECT (SELECT variables ->> 'compact_notification_started_at'
                     FROM session_variables WHERE session_id = $1)",
            &[&LOCAL_SESSION],
        )
        .await?
        .try_get(0)?;
    Ok(marker
        .as_deref()
        .map(|value| OffsetDateTime::parse(value, &Rfc3339))
        .transpose()?)
}

#[test]
fn held_post_compact_records_the_first_admitted_receipt_time() -> anyhow::Result<()> {
    let database = database()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let transcript = root.join("parent.jsonl");
    let transcript_path = transcript
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fixture transcript path must be UTF-8"))?;
    let received_at = OffsetDateTime::parse("2026-12-15T14:46:32Z", &Rfc3339)?;
    let replay_at = received_at + time::Duration::seconds(61);
    let handoff_deadline = received_at + time::Duration::seconds(1);
    assert!(received_at < handoff_deadline && handoff_deadline < replay_at);
    std::fs::write(
        &transcript,
        b"{\"subtype\":\"compact_boundary\",\"uuid\":\"old\",\"timestamp\":\"2026-12-15T14:45:00Z\"}\n",
    )?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-post-compact-time-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool).await?;
            pool.transaction(None, async |tx| {
                tx.execute(
                    "UPDATE sessions SET transcript_path = $2 WHERE id = $1",
                    &[&LOCAL_SESSION, &transcript_path],
                )
                .await?;
                Ok::<_, anyhow::Error>(())
            })
            .await?;
            let status: StatusSink = Arc::new(|_| {});
            let rows = HookRows::new(&pool, &status, None, HUB);
            let parent = rows
                .get(LOCAL_SESSION)
                .await?
                .ok_or_else(|| anyhow::anyhow!("fixture parent session missing"))?;
            let roots = TranscriptRoots {
                transcript_roots: std::slice::from_ref(&root),
                archive_dir: &root,
            };
            let reader = SessionTranscriptReader::new(&parent, HUB, &roots);
            let fixture = Arc::new(Fixture::default());
            let handlers = PostCompactHandlers {
                fixture: fixture.as_ref(),
                calls: AtomicUsize::new(0),
            };
            let driver = NativeRuleDriver::new(
                HubRuleSource::new(Arc::clone(&pool)),
                OwnedHubDriverStore::new(Arc::clone(&pool), HUB),
                hook_definition_reads(Arc::clone(&pool)),
                fixture.clone(),
            );
            let coordinator = SessionCoordinator::default();
            let (_worker_tx, worker_rx) = tokio::sync::watch::channel(None);
            let worker = WorkerOps::new(worker_rx);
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
                transcript: &reader,
                deferred: &UnboundDeferredMaterialization,
                handlers: &handlers,
                rules: &driver,
                observers: fixture.as_ref(),
                webhooks: fixture.as_ref(),
            };
            let mut manager = HookManager::default();
            let mut post_compact = event(LOCAL_SESSION);
            post_compact.event_type = HookEventType::PostCompact;
            post_compact.timestamp = received_at - time::Duration::seconds(30);
            post_compact
                .data
                .insert("transcript_path".into(), json!(transcript_path));
            post_compact.data.insert("trigger".into(), json!("manual"));
            deliver_at(&composition, &mut manager, &mut post_compact, received_at).await?;
            assert_eq!(handlers.calls.load(Ordering::Relaxed), 0);

            std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)?
                .write_all(
                    b"{\"subtype\":\"compact_boundary\",\"uuid\":\"new\",\"timestamp\":\"2026-12-15T14:46:45Z\"}\n",
                )?;
            let mut next = event(LOCAL_SESSION);
            next.data
                .insert("transcript_path".into(), json!(transcript_path));
            deliver_at(&composition, &mut manager, &mut next, replay_at).await?;
            assert_eq!(handlers.calls.load(Ordering::Relaxed), 1);
            assert_eq!(
                marker_time(&pool).await?,
                Some(received_at),
                "held PostCompact should record the original admitted time on its verified parent"
            );

            let mut forged = event(LOCAL_SESSION);
            forged.event_type = HookEventType::PostCompact;
            forged.timestamp = replay_at;
            forged
                .metadata
                .insert("_compaction_settled".into(), json!(true));
            deliver_at(&composition, &mut manager, &mut forged, replay_at).await?;
            assert_eq!(
                marker_time(&pool).await?,
                Some(received_at),
                "an event metadata flag cannot replace transcript proof"
            );
            Ok(())
        })
}
