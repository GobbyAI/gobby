//! The same launch on a real gterm host in a directory of its own.

use std::path::Path;

use gobby_terminals::control::Inventory;
use gobby_terminals::host::{HostOptions, HostSupervisor, open_control};
use gobby_test_support::full_daemon::ensure_gterm;
use gobby_test_support::signed_bash::launch_dir;

use super::*;

async fn listed(options: &HostOptions) -> anyhow::Result<Inventory> {
    Ok(open_control(options).await?.0.list().await?)
}

/// Waits until the pane shows `text`.
async fn shows(options: &HostOptions, pane: &str, text: &str) -> anyhow::Result<()> {
    timeout(PATIENCE, async {
        let (mut control, _) = open_control(options).await?;
        while !control
            .snapshot(pane, "text", 65_536, 40)
            .await?
            .text
            .contains(text)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the child never showed its variables")?
}

async fn launches(options: &HostOptions, supervisor: &HostSupervisor) -> anyhow::Result<()> {
    let hub = Hub::new().await?;
    let (_, fence) = hub.recovery_pool(7).await?;
    let pool = hub.coordinator_pool()?;
    pool.rebind_fence(fence.clone());
    let host = supervisor.start().await?;
    let (_ready, readiness) = watch::channel(Some(Ready {
        machine_id: options.machine_id.parse()?,
        host_epoch: host.epoch.clone(),
        fence,
    }));
    let spawner = LocalSpawner::new(pool, Arc::new(options.clone()), readiness);
    let launch = async |theme_from| {
        let mut row = terminal();
        row.machine_id = options.machine_id.parse()?;
        row.attempt_started_at = Utc::now();
        row.process = None;
        hub.insert(&row).await?;
        let script = "echo \"$NAME:$GOBBY_TERMINAL_ID\"; exec /bin/sleep 60";
        let outcome = spawner
            .launch(LocalSpawn {
                terminal_id: row.id,
                argv: ["/bin/sh", "-c", script].map(String::from).to_vec(),
                cwd: "/".into(),
                env: BTreeMap::from([("NAME".into(), "value".into())]),
                clear_env: true,
                cols: 120,
                rows: 40,
                theme_from,
            })
            .await;
        anyhow::Ok((hub.get(row.id).await?, outcome))
    };

    let (first, outcome) = launch(None).await?;
    let SpawnOutcome::Live {
        host_terminal_id, ..
    } = &outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(first.state, State::Live);
    assert_eq!(first.host_epoch.as_deref(), Some(host.epoch.as_str()));
    shows(options, host_terminal_id, &format!("value:{}", first.id)).await?;

    let source = ThemeSource::of(&first).context("the first child has a pane")?;
    let (second, outcome) = launch(Some(source)).await?;
    assert!(matches!(outcome, SpawnOutcome::Live { .. }), "{outcome:?}");
    assert_eq!(second.state, State::Live);
    let children = listed(options).await?.terminals;
    assert_eq!(children.len(), 2);
    for child in &children {
        assert_eq!(child["commit_state"], "committed", "{child}");
    }

    // The prepared child cannot be recorded, so the launch must find and end it.
    hub.fault(Some("terminal_write")).await?;
    let (third, outcome) = launch(None).await?;
    assert!(is_refused(&outcome), "{outcome:?}");
    assert_eq!(third.state, State::Pending, "its row cannot be written");
    let children = listed(options).await?.terminals;
    let third = third.id.to_string();
    assert!(children.iter().all(|child| child["terminal_id"] != third));
    assert_eq!(children.len(), 2);
    Ok(())
}

#[tokio::test]
#[ignore = "starts a real terminal host: run it in a session of its own"]
async fn a_real_host_starts_commits_and_ends_its_children() -> anyhow::Result<()> {
    let program = std::env::current_exe()?;
    let profile = program
        .parent()
        .and_then(Path::parent)
        .context("the test program lies in no profile directory")?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let home = launch_dir()?;
    let options = HostOptions {
        socket_dir: home.path().to_owned(),
        binary_path: ensure_gterm(&profile.join("gdaemon"), &root)?,
        machine_id: Uuid::new_v4().to_string(),
        gobby_home: Some(home.path().to_owned()),
        shutdown_grace: Duration::from_secs(2),
        ..HostOptions::default()
    };
    let authority = Arc::new(NoBindings);
    let supervisor = HostSupervisor::new(options.clone(), authority);

    // A failed assertion must not leave the host behind.
    let launched = std::panic::AssertUnwindSafe(launches(&options, &supervisor));
    let launched = futures_util::FutureExt::catch_unwind(launched).await;
    supervisor.drain().await?;
    launched.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The host is new and its rows are the test's own.
struct NoBindings;

impl gobby_terminals::host::EpochAuthority for NoBindings {
    fn bindings<'a>(
        &'a self,
        _epoch: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<Vec<gobby_terminals::host::EpochBinding>, HostFailure>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
}
