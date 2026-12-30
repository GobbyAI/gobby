use std::{future::Future, sync::Arc, time::Duration};

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_terminals::repository::{self, Terminal};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use time::OffsetDateTime;
use uuid::Uuid;

pub(crate) async fn seed_run_owned_terminal(
    pool: &Pool,
    parent: Uuid,
    child: Uuid,
    terminal: Uuid,
) -> anyhow::Result<Terminal> {
    pool.transaction(None, async |tx| -> anyhow::Result<_> {
        let pane = repository::get(tx, terminal).await?.expect("fixture pane");
        assert_eq!(pane.session_id, Some(child));
        assert!(pane.agent_run_id.is_none());
        let run = Uuid::new_v4();
        tx.execute(
            "INSERT INTO agent_runs (id, parent_session_id, child_session_id, terminal_id,
                                     machine_id, provider, prompt, status)
             VALUES ($1, $2, $3, $4, $5, 'codex', 'lock order fixture', 'success')",
            &[&run, &parent, &child, &terminal, &pane.machine_id],
        )
        .await?;
        tx.execute(
            "UPDATE terminals SET agent_run_id = $1 WHERE id = $2",
            &[&run, &terminal],
        )
        .await?;
        tx.execute(
            "UPDATE sessions SET agent_run_id = $1 WHERE id = $2",
            &[&run, &child],
        )
        .await?;
        let pane = repository::get(tx, terminal)
            .await?
            .expect("run-owned pane");
        assert_eq!(pane.session_id, Some(child));
        assert_eq!(pane.agent_run_id, Some(run));
        Ok(pane)
    })
    .await
}

/// Observe the pane lock while the operation waits on the held session row.
pub(crate) async fn with_session_held<T>(
    pool: &Pool,
    session: Uuid,
    terminal: Uuid,
    operation: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<(bool, T)> {
    let (locked, ready) = tokio::sync::oneshot::channel();
    let witness = pool.transaction(None, async |tx| -> anyhow::Result<bool> {
        tx.query_one(
            "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
            &[&session],
        )
        .await?;
        locked
            .send(())
            .map_err(|()| anyhow::anyhow!("operation stopped before the session lock"))?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            loop {
                poll.tick().await;
                let waiting: bool = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                        &[],
                    )
                    .await?
                    .try_get(0)?;
                if waiting {
                    return Ok::<_, TransactionError>(());
                }
            }
        })
        .await??;
        // Never wait on the pane with the session lock held.
        Ok(tx
            .query_opt(
                "SELECT id FROM terminals WHERE id = $1 FOR UPDATE SKIP LOCKED",
                &[&terminal],
            )
            .await?
            .is_none())
    });
    let run = async {
        ready.await?;
        operation.await
    };
    let (pane_locked, result) = tokio::join!(witness, run);
    Ok((pane_locked?, result?))
}

#[derive(Clone, Default)]
struct LogOutput(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The answer of `case`, with the lines this thread logged meanwhile.
pub(crate) async fn logged<T>(case: impl Future<Output = T>) -> (T, Vec<String>) {
    let output = LogOutput::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let output = output.clone();
            move || output.clone()
        })
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let answer = case.await;
    drop(guard);
    let bytes = output.0.lock().expect("log").clone();
    let text = String::from_utf8(bytes).expect("utf-8 log");
    (answer, text.lines().map(str::to_owned).collect())
}

pub(crate) fn event(event_type: HookEventType) -> HookEvent {
    HookEvent {
        event_type,
        session_id: "fixture-session".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        machine_id: None,
        project_id: None,
        user_id: None,
        task_id: None,
        workflow_id: None,
        cwd: None,
        data: Default::default(),
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

pub(crate) fn with_hook_database(
    test: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    with_hook_database_on(&mut tokio::runtime::Builder::new_current_thread(), test)
}

pub(crate) fn with_hook_database_on<T>(
    runtime: &mut tokio::runtime::Builder,
    test: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    with_hook_database_on_prepared(runtime, |_| Ok(()), test)
}

pub(crate) fn with_hook_database_on_prepared<T>(
    runtime: &mut tokio::runtime::Builder,
    prepare: impl FnOnce(&str) -> anyhow::Result<()>,
    test: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    prepare(database.url())?;
    runtime.enable_all().build()?.block_on(async {
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-composer-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        test(Arc::new(pool)).await
    })
}
