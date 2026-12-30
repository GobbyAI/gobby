//! Open panes outlive the daemon that started them: the services that own the terminals stop and
//! start again over one real gterm host, with a new process slot and a new lease epoch.

use std::collections::BTreeMap;

use chrono::Utc;
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_core::family::Extensions;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_terminals::family::WsRoutes;
use gobby_terminals::host::{HostInfo, HostSupervisor, open_control};
use gobby_terminals::local_spawn::{LocalSpawn, SpawnOutcome};
use gobby_terminals::repository::{self, Backend, Ownership, State, Terminal};
use gobby_terminals::write::{Kind, Origin, Outcome, Step, WriteRequest};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::full_daemon::ensure_gterm;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use gobby_test_support::signed_bash::launch_dir;
use serde_json::json;
use tokio::time::{sleep, timeout};

use super::*;
use crate::hub_launch::native::NativeLaunches;
use crate::wake_host::NativeComposerLedger;

const USER: Uuid = Uuid::from_u128(0x2758_7000_0000_4000_8000_0000_0000_0001);
const MACHINE: Uuid = Uuid::from_u128(0x2758_7000_0000_4000_8000_0000_0000_0002);
const PROJECT: Uuid = Uuid::from_u128(0x2758_7000_0000_4000_8000_0000_0000_0003);
const DEPLOYMENT: &str = "restart-fixture";
const PATIENCE: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);

/// Numbers its input lines, so a pane that started again would count from one. Ends on `quit`.
const COUNTING: &str = "n=0; echo ready; while read -r line && [ \"$line\" != quit ]; \
                        do n=$((n+1)); echo \"$n:$line\"; done";

struct World {
    database: RunDatabase,
    pool: Pool,
    home: std::path::PathBuf,
}

/// One daemon lifetime: its process slots and the services of its lease.
struct Lifetime {
    launches: Arc<NativeLaunches>,
    services: ActiveServices,
}

impl World {
    async fn new(home: &Path) -> Result<Self> {
        let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-restart-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                     VALUES ('{USER}', 'restart@example.test', 'Synthetic', 'synthetic');
                 INSERT INTO machines (id, hostname, owner_user_id)
                     VALUES ('{MACHINE}', 'restart', '{USER}');
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'restart');
                 INSERT INTO deployment_runtime
                     (deployment_token, fencing_epoch, grant_signing_secret)
                     VALUES ('{DEPLOYMENT}', 0, 'synthetic');"
            ))
            .await?;
        Ok(Self {
            database,
            pool,
            home: home.to_owned(),
        })
    }

    async fn options(&self) -> Result<HostOptions> {
        HostOptions::from_pool(&self.pool, &self.home, MACHINE.to_string())
            .await?
            .context("the terminal host is enabled")
    }

    /// Starts the services as a new daemon does after it took the lease at `epoch`, and waits
    /// until the claims of unfinished launches are restored.
    async fn start(&self, epoch: i64) -> Result<Lifetime> {
        self.pool
            .get()
            .await?
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2",
                &[&epoch, &DEPLOYMENT],
            )
            .await?;
        let mut extensions = Extensions::new();
        extensions.insert(NativeComposerLedger::default());
        extensions.insert(NativeLaunches::default());
        extensions.insert(SpawnOccupancy::default());
        let families = terminal_process_with(RouteBackend::Native, extensions)?;
        let mut bootstrap =
            gobby_core::bootstrap::parse_hub_database_bootstrap("bind_host: 127.0.0.1\n")?
                .context("fixture bootstrap")?;
        bootstrap.database_url = Some(self.database.url().to_owned());
        bootstrap.front_door.routes.insert(
            gobby_terminals::FAMILY_NAME.to_owned(),
            RouteBackend::Native,
        );
        let services = ActiveServices::start(
            &bootstrap,
            &RouteLatch::new(RouteBackend::Native, WsRoutes::Registered)?,
            &self.home,
            TokenSlot::default(),
            (&families, None),
            &NativeRoutes::default(),
            Some(WriteFence::new(DEPLOYMENT, epoch)),
        )
        .await?;
        let occupancy = families
            .ctx
            .extension::<SpawnOccupancy>()
            .context("the process has spawn claims")?;
        timeout(PATIENCE, async {
            while occupancy.holds_all(&[]).is_err() {
                sleep(POLL).await;
            }
        })
        .await
        .context("the owner never finished its first inventory")?;
        Ok(Lifetime {
            launches: families
                .ctx
                .extension::<NativeLaunches>()
                .context("native launches are selected")?,
            services,
        })
    }

    async fn row(&self, id: Uuid) -> Result<Terminal> {
        self.pool
            .read_snapshot(async |tx| anyhow::Ok(repository::get(tx, id).await?))
            .await?
            .context("the terminal row")
    }

    async fn reaches(&self, name: &str, id: Uuid, state: State) -> Result<Terminal> {
        timeout(PATIENCE, async {
            loop {
                let row = self.row(id).await?;
                if row.state == state {
                    return Ok(row);
                }
                sleep(POLL).await;
            }
        })
        .await
        .with_context(|| format!("the {name} terminal never became {state:?}"))?
    }

    /// Waits until the host shows `text` in the pane.
    async fn shows(&self, pane: &str, text: &str) -> Result<()> {
        let options = self.options().await?;
        timeout(PATIENCE, async {
            let (mut control, _) = open_control(&options).await?;
            while !control
                .snapshot(pane, "text", 65_536, 40)
                .await?
                .text
                .contains(text)
            {
                sleep(POLL).await;
            }
            anyhow::Ok(())
        })
        .await
        .with_context(|| format!("the pane never showed {text:?}"))?
    }

    /// Waits until the host has no running child in the pane.
    async fn ended(&self, pane: &str) -> Result<()> {
        let options = self.options().await?;
        timeout(PATIENCE, async {
            let (mut control, _) = open_control(&options).await?;
            while control
                .list()
                .await?
                .terminals
                .iter()
                .any(|child| child["host_terminal_id"] == pane)
            {
                sleep(POLL).await;
            }
            anyhow::Ok(())
        })
        .await
        .context("the host still lists the ended pane")?
    }
}

impl Lifetime {
    fn host(&self) -> Result<HostInfo> {
        self.services
            .terminals
            .as_ref()
            .and_then(|family| family.supervisor())
            .context("the services own the terminal host")?
            .record()
            .last
            .context("the owner has a host")
    }

    /// Launches `script` in a new pane and returns its live row and the pane's name.
    async fn launch(&self, world: &World, script: &str) -> Result<(Terminal, String)> {
        let now = Utc::now();
        let id = Uuid::new_v4();
        let row = Terminal {
            id,
            backend: Backend::Native,
            ownership: Ownership::Gobby,
            state: State::Pending,
            spawn_key: Some(format!("spawn-{id}")),
            machine_id: MACHINE,
            project_id: PROJECT,
            session_id: None,
            agent_run_id: None,
            locator: None,
            locator_key: None,
            title: None,
            host_epoch: None,
            rows: Some(40),
            cols: Some(120),
            attempt_generation: 1,
            attempt_started_at: now,
            process: None,
            unresolved_writes: json!({}),
            automatic_write_quarantined_at: None,
            automatic_write_quarantine_action_key: None,
            created_at: now,
            updated_at: now,
            liveness_at: None,
        };
        world
            .pool
            .transaction(None, async |tx| {
                anyhow::Ok(repository::insert(tx, &row).await?)
            })
            .await?;
        let runtime = self.launches.runtime().context("the owner launches")?;
        // The owner publishes its readiness just after the claims; until then nothing starts.
        let outcome = timeout(PATIENCE, async {
            loop {
                let spawn = LocalSpawn {
                    terminal_id: id,
                    argv: ["/bin/sh", "-c", script].map(String::from).to_vec(),
                    cwd: "/".into(),
                    env: BTreeMap::new(),
                    clear_env: true,
                    cols: 120,
                    rows: 40,
                    theme_from: None,
                };
                match runtime.launch(spawn).await {
                    SpawnOutcome::Refused(reason) if reason.ends_with("is not ready") => {
                        sleep(POLL).await;
                    }
                    outcome => return outcome,
                }
            }
        })
        .await
        .context("the owner never became ready")?;
        let SpawnOutcome::Live {
            host_terminal_id, ..
        } = outcome
        else {
            anyhow::bail!("{outcome:?}");
        };
        Ok((world.row(id).await?, host_terminal_id))
    }

    /// Types `line` and Enter into the terminal through the daemon's own write route.
    async fn types(&self, terminal_id: Uuid, line: &str) -> Result<()> {
        let route = self.services.route().context("the owner writes")?;
        for (kind, payload, submit) in [(Kind::Text, line, false), (Kind::Key, "enter", true)] {
            let outcome = route
                .coordinator()
                .write(WriteRequest {
                    terminal_id,
                    action_key: format!("restart:{}", Uuid::new_v4()),
                    origin: Origin::Daemon,
                    step: Step {
                        kind,
                        payload: payload.to_owned(),
                        submit,
                    },
                    lease: None,
                    idempotency_key: None,
                    fence: None,
                })
                .await;
            anyhow::ensure!(matches!(outcome, Ok(Outcome::Delivered)), "{outcome:?}");
        }
        Ok(())
    }
}

async fn restarts(world: &World) -> Result<()> {
    let first = world.start(1).await?;
    let host = first.host()?;
    let (kept, pane) = first.launch(world, COUNTING).await?;
    assert_eq!(kept.state, State::Live);
    world.shows(&pane, "ready").await?;
    first.types(kept.id, "before").await?;
    world.shows(&pane, "1:before").await?;

    let gate = world.home.join("leave");
    let waiting = format!(
        "while [ ! -e '{}' ]; do /bin/sleep 0.05; done",
        gate.display()
    );
    let (left, left_pane) = first.launch(world, &waiting).await?;
    assert_eq!(left.state, State::Live);

    first.services.stop(false, None).await?;
    std::fs::write(&gate, "")?;
    world.ended(&left_pane).await?;
    assert_eq!(
        world.row(left.id).await?.state,
        State::Live,
        "nobody settles an exit while no daemon runs"
    );

    let second = world.start(2).await?;
    let adopted = second.host()?;
    assert_eq!(
        (adopted.pid, &adopted.epoch),
        (host.pid, &host.epoch),
        "the new daemon adopts the running host"
    );
    world.reaches("left", left.id, State::Exited).await?;

    let now = world.row(kept.id).await?;
    assert_eq!(now.state, State::Live);
    assert_eq!(now.host_epoch, kept.host_epoch);
    assert_eq!(now.locator, kept.locator);
    assert_eq!(now.process, kept.process);
    assert_eq!(now.attempt_generation, kept.attempt_generation);
    second.types(kept.id, "after").await?;
    world.shows(&pane, "2:after").await?;

    // An end that only the host reports reaches the new daemon.
    second.types(kept.id, "quit").await?;
    world.reaches("kept", kept.id, State::Exited).await?;
    second.services.stop(false, None).await
}

#[tokio::test]
#[ignore = "starts a real terminal host: run it in a session of its own"]
async fn open_panes_outlive_the_daemon_that_started_them() -> Result<()> {
    let program = std::env::current_exe()?;
    let profile = program
        .parent()
        .and_then(Path::parent)
        .context("the test program lies in no profile directory")?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let gterm = ensure_gterm(&profile.join("gdaemon"), &root)?;
    let home = launch_dir()?;
    std::fs::write(home.path().join("machine_id"), MACHINE.to_string())?;
    std::fs::create_dir(home.path().join("bin"))?;
    std::fs::copy(gterm, home.path().join("bin/gterm"))?;
    let world = World::new(home.path()).await?;
    let options = world.options().await?;

    // A failed assertion must not leave the host behind.
    let restarted = std::panic::AssertUnwindSafe(restarts(&world));
    let restarted = futures_util::FutureExt::catch_unwind(restarted).await;
    HostSupervisor::new(options, Arc::new(EmptyAuthority))
        .drain()
        .await?;
    restarted.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
