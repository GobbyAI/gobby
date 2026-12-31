//! The agent monitor's resume of parked runs, driven through its production registration
//! (`runner_lifecycle_agents.py:355`).

use std::path::Path;

use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_core::periodic::{NativeOutcome, NativeStep, NativeStop};
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeContext};
use tokio::sync::watch;

use super::*;

type Host = Option<Arc<SpawnHost>>;

/// The step from the production registry, with only a spawn slot.
fn construct(host: Host) -> Result<(watch::Sender<Host>, Arc<dyn NativeStep>)> {
    let entry = NATIVE_STEPS
        .iter()
        .find(|entry| entry.group == "agent-monitor" && entry.step == "parked-non-task-resume")
        .expect("the production registry must declare the parked run resume");
    let (binding, slot) = watch::channel(host);
    let mut extensions = Extensions::default();
    extensions.insert(slot);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: "/unused".into(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let step = (entry.construct)(&NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: Some(&family),
        native_families: None,
        clock: None,
    })?;
    Ok((binding, step))
}

/// One pass. A failure inside the step never fails the monitor.
async fn relaunched(step: &Arc<dyn NativeStep>) -> u64 {
    let (_stop, stop) = watch::channel(false);
    let outcome = step.run(NativeStop(stop)).await;
    let count = outcome.count.expect("the step reports a count");
    assert_eq!(
        outcome,
        NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
            count: Some(count),
        }
    );
    count
}

#[test]
fn a_pass_settles_an_earlier_launch_before_it_retries_a_parked_run() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let dead = stopped_launch(pool, original.run).await?;
        exit_terminal(pool, dead).await?;
        let waiting = park(pool, registry, spawn_arguments()).await?;

        let (host, io) = next_host(pool, FakeIo::default())?;
        let (_binding, step) = construct(Some(host))?;
        assert_eq!(relaunched(&step).await, 1);
        let settled = successors(pool, dead).await?;
        let retried = successors(pool, waiting.run).await?;
        assert_eq!((settled.len(), retried.len()), (1, 1));
        let expected = [
            ("revoke", dead),
            ("prepare", settled[0]),
            ("launch", settled[0]),
            ("revoke", waiting.run),
            ("prepare", retried[0]),
            ("launch", retried[0]),
        ];
        assert_eq!(effects(&io), expected);

        assert_eq!(relaunched(&step).await, 0);
        assert_eq!(effects(&io), expected, "a second pass repeated a launch");
        Ok(())
    })
}

#[test]
fn a_launch_in_doubt_is_settled_by_a_later_pass_and_only_once() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let (first, _) = next_host(
            pool,
            FakeIo {
                lost_hub_replies: 1,
                scan_health: true,
                ..FakeIo::default()
            },
        )?;
        let run = in_doubt(first.relaunch(original.run).await);

        let (host, io) = next_host(
            pool,
            FakeIo {
                scan_health: true,
                ..FakeIo::default()
            },
        )?;
        let (_binding, step) = construct(Some(host))?;
        assert_eq!(relaunched(&step).await, 0);
        assert_eq!(launches(&io), 0, "a launch in doubt was repeated");
        assert_eq!(successors(pool, original.run).await?, [run]);
        assert_eq!(successors(pool, run).await?, Vec::<Uuid>::new());

        *io.dead_scan_run.lock().unwrap() = Some(run);
        relaunched(&step).await;
        let settled = successors(pool, run).await?;
        assert_eq!(settled.len(), 1);
        for _ in 0..2 {
            assert_eq!(relaunched(&step).await, 0);
        }
        assert_eq!(successors(pool, original.run).await?, [run]);
        assert_eq!(successors(pool, run).await?, settled);
        assert_eq!(successors(pool, settled[0]).await?, Vec::<Uuid>::new());
        assert_eq!(launches(&io), 1);
        Ok(())
    })
}

#[test]
fn a_pass_leaves_a_parked_run_of_a_task_to_the_dispatcher() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let mut args = spawn_arguments();
        args["task_id"] = json!(TASK);
        let owned = park(pool, registry, args).await?;
        let free = park(pool, registry, spawn_arguments()).await?;
        let before = run_row(pool, owned.run).await?;

        let (host, _) = next_host(pool, FakeIo::default())?;
        let (_binding, step) = construct(Some(host))?;
        assert_eq!(relaunched(&step).await, 1);
        assert_eq!(successors(pool, free.run).await?.len(), 1);
        assert_eq!(successors(pool, owned.run).await?, Vec::<Uuid>::new());
        assert_eq!(run_row(pool, owned.run).await?, before);
        Ok(())
    })
}

#[test]
fn a_pass_without_a_bound_host_waits_for_one() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let before = stored(pool).await?;
        let (binding, step) = construct(None)?;
        assert_eq!(relaunched(&step).await, 0);
        assert_eq!(stored(pool).await?, before);

        let (host, _) = next_host(pool, FakeIo::default())?;
        binding.send_replace(Some(host));
        assert_eq!(relaunched(&step).await, 1);
        assert_eq!(successors(pool, original.run).await?.len(), 1);
        Ok(())
    })
}

#[test]
fn a_pass_of_a_replaced_daemon_changes_nothing() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let dead = stopped_launch(pool, original.run).await?;
        exit_terminal(pool, dead).await?;
        let waiting = park(pool, registry, spawn_arguments()).await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        let (binding, step) = construct(Some(Arc::clone(&host)))?;
        let before = stored(pool).await?;

        store_epoch(pool, 2).await?;
        assert!(matches!(
            host.settle_relaunches().await,
            Err(gobby_daemon::agent_spawn::SpawnError::Unavailable)
        ));
        assert_eq!(relaunched(&step).await, 0);
        assert!(effects(&io).is_empty());
        assert_eq!(stored(pool).await?, before);

        pool.revoke_fence();
        pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
        let (host, _) = next_host(pool, FakeIo::default())?;
        binding.send_replace(Some(host));
        assert_eq!(relaunched(&step).await, 1);
        assert_eq!(successors(pool, dead).await?.len(), 1);
        assert_eq!(successors(pool, waiting.run).await?.len(), 1);
        Ok(())
    })
}
