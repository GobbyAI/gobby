use std::{sync::Arc, time::Duration};

use gobby_ai::config::EmbeddingBinding;
use gobby_ai::switch::coordinator::{
    CoordinatorError, EmbeddingSwitchCoordinator, SwitchControl, SwitchOperationStatus, SwitchRun,
    SwitchRunInput, SwitchRunner,
};
use gobby_core::{
    embedding_generation::{EmbeddingGenerationSnapshot, SwitchJournal, SwitchPhase},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::SchemaRunner,
};
use gobby_runtime::{embedding_switch::EmbeddingSwitchJournal, secrets::SecretStore};
use gobby_test_support::{
    database::{RunDatabase, start_run_database},
    hub_guard::{DbUrlError, check_test_hub, database_url_for_tests},
};
use tokio::sync::{mpsc, oneshot};

const RUN_ID: &str = "1024-cafe4080";
const JOURNAL_KEY: &str = "ai.embeddings.switch_run";
const PROMPT: &str =
    "Instruct: Given a search query, retrieve relevant passages that answer the query\nQuery: ";
const WATCHDOG: Duration = Duration::from_secs(10);

fn binding() -> EmbeddingBinding {
    EmbeddingBinding {
        model: "fixture-active".into(),
        api_base: Some("http://127.0.0.1:9/v1".into()),
        api_key: None,
        dim: 768,
        query_prefix: None,
    }
}

struct TestDb {
    pool: Arc<Pool>,
    secrets: Arc<SecretStore>,
    _home: tempfile::TempDir,
    _run: RunDatabase,
}

impl TestDb {
    fn new() -> Option<Self> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => return None,
            Err(error) => panic!("{error}"),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("isolated test hub");
        let run = start_run_database(&guard).expect("isolated database for the coordinator");
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect to run database");
        SchemaRunner::new(&mut client, "public")
            .and_then(|runner| {
                runner
                    .with_catalog_lock_wait(
                        SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                        SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    )
                    .apply()
            })
            .expect("apply the test schema");
        let pool = Arc::new(
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-test-ai-switch-coordinator".into(),
                    acquire_timeout: WATCHDOG,
                },
            )
            .expect("build test pool"),
        );
        let home = tempfile::tempdir().expect("isolated secret store directory");
        let secrets = Arc::new(SecretStore::new(
            Arc::clone(&pool),
            home.path().to_path_buf(),
        ));
        Some(Self {
            pool,
            secrets,
            _home: home,
            _run: run,
        })
    }

    fn coordinator(
        &self,
    ) -> (
        Arc<EmbeddingSwitchCoordinator>,
        mpsc::UnboundedReceiver<Launch>,
    ) {
        let (launched, launches) = mpsc::unbounded_channel();
        let coordinator = EmbeddingSwitchCoordinator::new(
            Arc::clone(&self.pool),
            Arc::clone(&self.secrets),
            Arc::new(ScriptedRunner { launched }),
        );
        (Arc::new(coordinator), launches)
    }

    async fn persist(&self, expected_run: Option<&str>, journal: Option<&SwitchJournal>) {
        let snapshot = EmbeddingGenerationSnapshot::read(&self.pool).await.unwrap();
        EmbeddingSwitchJournal::new(&self.pool, &self.secrets)
            .compare_and_set_switch_journal(snapshot.revision, expected_run, journal)
            .await
            .expect("persist scripted journal transition");
    }

    async fn journal(&self) -> Option<SwitchJournal> {
        EmbeddingGenerationSnapshot::read(&self.pool)
            .await
            .unwrap()
            .rows
            .into_iter()
            .find(|row| row.key == JOURNAL_KEY)
            .map(|row| serde_json::from_value(row.value).expect("valid persisted journal"))
    }
}

fn journal(phase: SwitchPhase) -> SwitchJournal {
    SwitchJournal {
        run_id: RUN_ID.into(),
        catalog_key: "qwen3-0.6b-q8".into(),
        target_dim: 1024,
        target_model: "qwen3-embedding:0.6b-q8_0".into(),
        target_query_prefix: Some(PROMPT.into()),
        target_api_base: Some("http://127.0.0.1:11434/v1".into()),
        provider: "ollama".into(),
        phase,
        started_at: "2026-01-01T00:00:00+00:00".into(),
        updated_at: "2026-01-01T00:00:00+00:00".into(),
        old_catalog_id: None,
        old_dim: None,
        old_physical_names: Default::default(),
        physical_names: Default::default(),
        caught_up_watermark: 0,
        error: None,
    }
}

struct Launch {
    journal: SwitchJournal,
    binding: Option<EmbeddingBinding>,
    control: SwitchControl,
    finish: oneshot::Sender<Result<(), String>>,
}

struct ScriptedRunner {
    launched: mpsc::UnboundedSender<Launch>,
}

impl SwitchRunner for ScriptedRunner {
    fn run(
        &self,
        SwitchRunInput {
            journal,
            binding,
            control,
        }: SwitchRunInput,
    ) -> SwitchRun<'_> {
        Box::pin(async move {
            let (finish, result) = oneshot::channel();
            self.launched
                .send(Launch {
                    journal,
                    binding,
                    control,
                    finish,
                })
                .map_err(|_| "script's launch receiver closed".to_owned())?;
            result
                .await
                .map_err(|_| "script's runner dropped".to_owned())?
        })
    }
}

async fn launched(launches: &mut mpsc::UnboundedReceiver<Launch>) -> Launch {
    tokio::time::timeout(WATCHDOG, launches.recv())
        .await
        .expect("runner must be scheduled")
        .expect("runner still available")
}

fn assert_status(reply: SwitchOperationStatus, id: Option<&str>, status: &str, message: &str) {
    assert_eq!(
        (
            reply.run_id.as_deref(),
            reply.status.as_str(),
            reply.message.as_str()
        ),
        (id, status, message)
    );
}

async fn idle(coordinator: &EmbeddingSwitchCoordinator) -> SwitchOperationStatus {
    tokio::time::timeout(WATCHDOG, async {
        loop {
            let status = coordinator
                .status()
                .await
                .expect("converge to durable status");
            if status.status != "running" {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runner settled")
}

fn spawn_abort(
    coordinator: &Arc<EmbeddingSwitchCoordinator>,
) -> tokio::task::JoinHandle<Result<SwitchOperationStatus, CoordinatorError>> {
    let coordinator = Arc::clone(coordinator);
    tokio::spawn(async move { coordinator.abort(None).await })
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("coordinator runtime")
}

#[test]
fn pending_gc_blocks_start_until_cleanup_removes_journal() {
    let Some(db) = TestDb::new() else { return };
    runtime().block_on(async {
        let (coordinator, mut launches) = db.coordinator();
        let gc = journal(SwitchPhase::Gc);
        db.persist(None, Some(&gc)).await;
        let before = EmbeddingGenerationSnapshot::read(&db.pool).await.unwrap();
        let mut replacement = journal(SwitchPhase::Staging);
        replacement.run_id = "1024-cafe4081".into();

        assert_eq!(
            coordinator.start(replacement.clone(), binding()).await,
            Err(CoordinatorError::PersistedConflict {
                run_id: gc.run_id.clone(),
                phase: SwitchPhase::Gc,
            })
        );
        assert_eq!(db.journal().await, Some(gc.clone()));
        assert_eq!(
            EmbeddingGenerationSnapshot::read(&db.pool)
                .await
                .unwrap()
                .revision,
            before.revision
        );
        assert!(matches!(
            launches.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        db.persist(Some(&gc.run_id), None).await;
        assert_status(
            coordinator
                .start(replacement.clone(), binding())
                .await
                .unwrap(),
            Some(&replacement.run_id),
            "started",
            "Embedding switch started",
        );
        let launch = launched(&mut launches).await;
        assert_eq!(launch.journal, replacement);
        launch.finish.send(Ok(())).unwrap();
        idle(&coordinator).await;
    });
}

#[test]
fn leftover_aborted_journal_blocks_start_until_cleanup_removes_it() {
    // F2 ruling 31ce06a9: Python refuses any different run id until cleanup deletes
    // the aborted journal; replacing it would orphan the aborted run's staged names.
    let Some(db) = TestDb::new() else { return };
    runtime().block_on(async {
        let (coordinator, mut launches) = db.coordinator();
        let mut aborted = journal(SwitchPhase::Aborted);
        aborted.error = Some("cleanup needs retry".into());
        db.persist(None, Some(&aborted)).await;
        let before = EmbeddingGenerationSnapshot::read(&db.pool).await.unwrap();
        let mut replacement = journal(SwitchPhase::Staging);
        replacement.run_id = "1024-cafe4081".into();

        assert_eq!(
            coordinator.start(replacement.clone(), binding()).await,
            Err(CoordinatorError::PersistedConflict {
                run_id: aborted.run_id.clone(),
                phase: SwitchPhase::Aborted,
            })
        );
        assert_eq!(db.journal().await, Some(aborted.clone()));
        assert_eq!(
            EmbeddingGenerationSnapshot::read(&db.pool)
                .await
                .unwrap()
                .revision,
            before.revision
        );
        assert!(matches!(
            launches.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        db.persist(Some(&aborted.run_id), None).await;
        assert_status(
            coordinator
                .start(replacement.clone(), binding())
                .await
                .unwrap(),
            Some(&replacement.run_id),
            "started",
            "Embedding switch started",
        );
        let launch = launched(&mut launches).await;
        assert_eq!(launch.journal, replacement);
        launch.finish.send(Ok(())).unwrap();
        idle(&coordinator).await;
    });
}

#[test]
fn coordinator_matches_python() {
    let Some(db) = TestDb::new() else { return };
    runtime().block_on(async {
        let (coordinator, mut launches) = db.coordinator();
        let staging = journal(SwitchPhase::Staging);
        assert_status(
            coordinator
                .start(staging.clone(), binding())
                .await
                .expect("fresh start must launch a runner"),
            Some(RUN_ID),
            "started",
            "Embedding switch started",
        );
        let launch = launched(&mut launches).await;
        assert_eq!(launch.journal, staging);
        assert_eq!(launch.binding, Some(binding()));
        assert_eq!(db.journal().await, Some(staging.clone()));
        assert_status(
            coordinator.status().await.unwrap(),
            Some(RUN_ID),
            "running",
            "Embedding switch is running",
        );
        assert_eq!(
            coordinator.start(staging, binding()).await,
            Err(CoordinatorError::Active(RUN_ID.into()))
        );
        assert_eq!(
            coordinator.resume(Some(binding())).await,
            Err(CoordinatorError::Active(RUN_ID.into()))
        );

        let abort = spawn_abort(&coordinator);
        tokio::time::timeout(WATCHDOG, launch.control.abort_requested())
            .await
            .unwrap();
        let mut aborted = journal(SwitchPhase::Aborted);
        aborted.error = Some("cleanup needs retry: api_key=fixture-placeholder".into());
        db.persist(Some(RUN_ID), Some(&aborted)).await;
        launch
            .finish
            .send(Err("cleanup needs retry".into()))
            .unwrap();
        assert_status(
            abort.await.unwrap().unwrap(),
            Some(RUN_ID),
            "failed",
            "cleanup needs retry",
        );
        assert_status(
            idle(&coordinator).await,
            Some(RUN_ID),
            "aborted",
            "Embedding switch is persisted and idle; last error: cleanup needs retry: api_key=<redacted>",
        );

        let retry = spawn_abort(&coordinator);
        let cleanup = launched(&mut launches).await;
        assert_eq!(cleanup.binding, None);
        assert_eq!(cleanup.journal, aborted);
        db.persist(Some(RUN_ID), None).await;
        cleanup.finish.send(Ok(())).unwrap();
        assert_status(
            retry.await.unwrap().unwrap(),
            Some(RUN_ID),
            "aborted",
            "Embedding switch aborted safely",
        );
        assert_status(
            idle(&coordinator).await,
            None,
            "not_found",
            "No embedding switch exists",
        );

        for phase in [SwitchPhase::Staging, SwitchPhase::Building] {
            db.persist(None, Some(&journal(phase))).await;
            let abort = spawn_abort(&coordinator);
            let cleanup = launched(&mut launches).await;
            assert_eq!(cleanup.binding, None);
            assert_eq!(cleanup.journal.phase, SwitchPhase::Aborted);
            assert_eq!(db.journal().await.unwrap().phase, SwitchPhase::Aborted);
            db.persist(Some(RUN_ID), None).await;
            cleanup.finish.send(Ok(())).unwrap();
            assert_status(
                abort.await.unwrap().unwrap(),
                Some(RUN_ID),
                "aborted",
                "Embedding switch aborted safely",
            );
            assert_status(
                idle(&coordinator).await,
                None,
                "not_found",
                "No embedding switch exists",
            );
        }

        assert_status(
            coordinator.resume(Some(binding())).await.unwrap(),
            None,
            "not_found",
            "No embedding switch to resume",
        );
        db.persist(None, Some(&journal(SwitchPhase::Building)))
            .await;
        assert_status(
            coordinator.resume(Some(binding())).await.unwrap(),
            Some(RUN_ID),
            "resumed",
            "Embedding switch resumed",
        );
        let flipping = launched(&mut launches).await;
        assert_eq!(flipping.binding, Some(binding()));
        flipping.control.mark_flipping_started();
        assert_status(
            coordinator.abort(None).await.unwrap(),
            Some(RUN_ID),
            "too_late",
            "Embedding switch is already flipping and will complete forward",
        );
        db.persist(Some(RUN_ID), None).await;
        flipping.finish.send(Ok(())).unwrap();
        assert_status(
            idle(&coordinator).await,
            None,
            "not_found",
            "No embedding switch exists",
        );

        let staging = journal(SwitchPhase::Staging);
        assert_status(
            coordinator.start(staging, binding()).await.unwrap(),
            Some(RUN_ID),
            "started",
            "Embedding switch started",
        );
        let slow = launched(&mut launches).await;
        tokio::time::pause();
        let wait_started = tokio::time::Instant::now();
        let abort = spawn_abort(&coordinator);
        tokio::time::timeout(WATCHDOG, slow.control.abort_requested())
            .await
            .expect("abort must signal the live runner");
        tokio::time::advance(Duration::from_millis(29_999)).await;
        tokio::task::yield_now().await;
        assert!(!abort.is_finished(), "abort waits a full 30 seconds");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_status(
            abort.await.unwrap().unwrap(),
            Some(RUN_ID),
            "timeout",
            "Embedding switch cleanup is still running",
        );
        // The timer wheel rounds deadlines up to milliseconds.
        assert!(wait_started.elapsed() <= Duration::from_millis(30_002));
        tokio::time::resume();
        assert_status(
            coordinator.status().await.unwrap(),
            Some(RUN_ID),
            "running",
            "Embedding switch is running",
        );
        db.persist(Some(RUN_ID), None).await;
        slow.finish
            .send(Ok(()))
            .expect("timeout must leave the runner alive");
        assert_status(
            idle(&coordinator).await,
            None,
            "not_found",
            "No embedding switch exists",
        );
    });
}

#[test]
fn restart_does_not_resume_without_request() {
    let Some(db) = TestDb::new() else { return };
    runtime().block_on(async {
        let staging = journal(SwitchPhase::Staging);
        db.persist(None, Some(&staging)).await;
        let (coordinator, mut launches) = db.coordinator();
        assert_eq!(db.journal().await, Some(staging.clone()));
        assert!(matches!(
            launches.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_status(
            coordinator
                .resume(Some(binding()))
                .await
                .expect("explicit resume must launch the persisted run"),
            Some(RUN_ID),
            "resumed",
            "Embedding switch resumed",
        );
        let resumed = launched(&mut launches).await;
        assert_eq!(resumed.journal, staging);
        assert_eq!(resumed.binding, Some(binding()));
        let building = journal(SwitchPhase::Building);
        db.persist(Some(RUN_ID), Some(&building)).await;
        resumed.finish.send(Ok(())).unwrap();
        assert_status(
            idle(&coordinator).await,
            Some(RUN_ID),
            "building",
            "Embedding switch is persisted and idle",
        );
        assert_eq!(db.journal().await, Some(building));
    });
}
