//! One completion waiter serves agent runs, pipeline runs and expansions. The durable read of
//! every wait here stays pending, so only a delivery can release it.

use std::path::PathBuf;

use gobby_agents::completion_wait::{CompletionRead, CompletionUnread, DurableCompletion};
use gobby_agents::run_outcome::get_run_outcome;
use gobby_ai::AiState;
use gobby_ai::config::SecretSource;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::TextGenerationService;
use gobby_pipelines::executor::{WaitFailure, WaitHost, WaitRequest};
use gobby_runtime::secrets::SecretError;
use tokio::sync::watch;

use super::*;
use crate::expansion_runtime::{self, ExpansionRuntime};
use crate::pipeline_host::{ExecutionCompletions, PipelineWaitHost};

struct NeverSettled;

impl CompletionRead for NeverSettled {
    fn read(&self, _id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        Box::pin(async { Ok(DurableCompletion::Pending) })
    }
}

struct NoProvider;

impl AiHost for NoProvider {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("a completion must not send provider traffic");
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("a completion must not start a provider process");
    }

    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

impl SecretSource for NoProvider {
    fn open_sealed<'a>(
        &'a self,
        _token: &'a str,
        _aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("a completion must not open secrets");
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a completion must not resolve provider credentials");
    }
}

/// A pipeline step's wait on `id`.
async fn wait(
    waiter: &Arc<CompletionWaiter>,
    id: Uuid,
    seconds: u64,
) -> Result<Value, WaitFailure> {
    PipelineWaitHost::new(Arc::clone(waiter), Arc::new(NeverSettled))
        .wait(WaitRequest {
            completion_id: id,
            timeout: Some(Duration::from_secs(seconds)),
            project_id: PROJECT,
            execution_id: Uuid::from_u128(0x5210),
            session_id: None,
        })
        .await
}

fn ending() -> CompletionHandoff {
    CompletionHandoff::Existing {
        run_id: RUN,
        message: Some("The ending committed".into()),
    }
}

#[tokio::test]
async fn one_shared_waiter_releases_a_waiter_of_each_kind() -> Result<()> {
    let hub = Hub::new().await?;
    let mut extensions = Extensions::new();
    let registry = RecoveryRegistry::default();
    let (port, _retry) = NativePort::new();
    extensions.insert(registry.clone());
    extensions.insert(port);
    let wakes: Arc<dyn WakeDispatcher> = hub.wakes.clone();
    extensions.insert(wakes);
    let (_config, config) = watch::channel(None);
    let ai = AiState::new(config, Arc::new(NoProvider), Arc::new(NoProvider));
    extensions.insert_shared(Arc::new(TextGenerationService::new(ai)));
    let ctx = FamilyContext::unconfigured();
    install(&ctx, &mut extensions, hub.pool.clone(), MACHINE);
    expansion_runtime::install(&ctx, &mut extensions, hub.pool.clone(), MACHINE);
    let waiter = extensions
        .get::<CompletionWaiter>()
        .expect("the daemon offers one completion waiter");
    let expansions = extensions
        .get::<ExpansionRuntime>()
        .expect("the daemon offers its expansion runtime");

    // An agent run, through the registered recovery step.
    hub.run(RUN, MACHINE, "success", None, &[FIRST]).await?;
    let steps = registry.freeze();
    let barrier = BarrierOutcome {
        session_recovery_safe: true,
        ..BarrierOutcome::fail_closed()
    };
    let recovery = steps[0].step.run(
        &ctx,
        StepInput {
            spawn: SpawnKind::FirstStart,
            restart_horizon_ms: 0,
            drain: None,
            outcome: Some(&barrier),
            barrier: None,
            barrier_complete: Some(true),
        },
    );
    let (released, recovered) = tokio::join!(wait(&waiter, RUN, 10), recovery);
    assert_eq!(recovered, Ok(StepOutput::Done));
    assert_eq!(released.expect("agent run")["status"], "success");

    // A pipeline run, through the delivery that shares the waiter.
    let execution = Uuid::from_u128(0x5211);
    let pipelines =
        ExecutionCompletions::new(hub.pool.clone(), Arc::clone(&waiter), hub.mailbox.clone());
    let (released, ()) = tokio::join!(
        wait(&waiter, execution, 10),
        pipelines.notify_completion(execution, "completed", "fixture", None, None),
    );
    assert_eq!(released.expect("pipeline run")["status"], "completed");

    // An expansion, through the runtime the daemon offers.
    let (task, expansion) = (Uuid::from_u128(0x5212), Uuid::from_u128(0x5213));
    let client = hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, seq_num) VALUES ($1, $2, 'fixture', 1)",
            &[&task, &PROJECT],
        )
        .await?;
    client
        .execute(
            "INSERT INTO expansion_runs
                 (id, parent_task_id, project_id, status, input_source, options_json)
             VALUES ($1, $2, $3, 'pending', 'task', '{}')",
            &[&expansion, &task, &PROJECT],
        )
        .await?;
    drop(client);
    let (released, cancelled) = tokio::join!(
        wait(&waiter, expansion, 10),
        expansions.cancel(FIRST, expansion),
    );
    cancelled?;
    assert_eq!(released.expect("expansion")["status"], "cancelled");
    Ok(())
}

#[tokio::test]
async fn a_refused_settlement_still_releases_the_waiter_with_the_durable_outcome() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "error", None, &[FIRST]).await?;
    let _owner = hub.refuse_settlement().await?;
    let waiter = Arc::new(CompletionWaiter::default());
    let delivery = hub.delivery_with(Arc::clone(&waiter));
    let handoff = ending();

    let (released, delivered) = tokio::join!(wait(&waiter, RUN, 10), delivery.deliver(&handoff));
    assert!(delivered.is_err());
    assert_eq!(hub.subscribers(RUN).await?, [FIRST]);
    let DurableCompletion::Settled(outcome) = get_run_outcome(&hub.pool, RUN).await? else {
        panic!("the ended run has a durable outcome");
    };
    assert_eq!(released, Ok(outcome));
    Ok(())
}

#[tokio::test]
async fn a_run_parked_by_a_daemon_stop_releases_no_waiter() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "cancelled", Some("daemon_stop"), &[FIRST])
        .await?;
    let waiter = Arc::new(CompletionWaiter::default());
    let delivery = hub.delivery_with(Arc::clone(&waiter));
    let handoff = ending();

    let (released, delivered) = tokio::join!(wait(&waiter, RUN, 2), delivery.deliver(&handoff));
    delivered?;
    assert_eq!(released, Err(WaitFailure::TimedOut));
    assert_eq!(hub.subscribers(RUN).await?, [FIRST]);
    Ok(())
}
