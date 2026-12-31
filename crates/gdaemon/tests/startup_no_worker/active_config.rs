use std::collections::BTreeSet;
use std::sync::Arc;

use gobby_core::grant::deployment_token;
use gobby_daemon::node_setup::config::{SERVICE_COMMAND_TIMEOUT_KEY, service_command_timeout};
use gobby_runtime::config_write::{ConfigWrite, commit};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::{ConfigPatch, SecretUpdate};

use super::*;

const EFFECTIVE: &str = "/api/config/effective";
const LIVE: &str = "indexing.respect_gitignore";
const RESTART: &str = "database_concurrency.native_pool_share";
const SECRET: &str = "databases.qdrant.api_key";
const SENTINEL: &str = "fixture-only-active-binding-27559";
const REMOVED: &str = "voice.tts_temperature";

struct ConfigFixture {
    root: FixtureRoot,
    runtime: tokio::runtime::Runtime,
    pool: Arc<Pool>,
    store: SecretStore,
    token: String,
}

impl ConfigFixture {
    fn new(run: &RunDatabase) -> Result<Self> {
        seed(&mut client(run.url())?, false)?;
        let root = FixtureRoot::new(run.url());
        let pool = Arc::new(Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-active-config-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let store = SecretStore::new(Arc::clone(&pool), root.path().to_owned());
        runtime.block_on(store.ensure_ready())?;
        let token = deployment_token(root.path());
        Ok(Self {
            root,
            runtime,
            pool,
            store,
            token,
        })
    }

    fn write(
        &self,
        expected_revision: i64,
        values: &[(&str, &str)],
        secrets: Vec<(String, SecretUpdate)>,
    ) -> Result<i64> {
        let patch = ConfigPatch {
            values: values
                .iter()
                .map(|(key, value)| {
                    Ok((
                        (*key).to_owned(),
                        gobby_runtime::json::parse(value.as_bytes())?,
                    ))
                })
                .collect::<Result<_>>()?,
            unset: BTreeSet::new(),
            secrets,
        };
        let result = self.runtime.block_on(commit(
            &self.pool,
            &self.store,
            &ConfigWrite {
                patch: &patch,
                expected_revision,
                source: "user",
                allow_internal: false,
                namespace: None,
            },
        ))?;
        Ok(result.revision)
    }

    fn authorization(&self) -> Result<String> {
        let key = read_hub_database_bootstrap_file(&self.root.bootstrap_path())?
            .and_then(|bootstrap| bootstrap.api_key)
            .context("the boot adopted its local API key")?;
        Ok(format!("Authorization: Bearer {key}\r\n"))
    }

    fn ready(&self, boot: &mut Boot) -> Result<()> {
        let port = self.root.ports.http;
        wait_for_row_matching(boot, port, BOOT_WAIT, |row| row["done"] == true).map_err(
            |seen| anyhow::anyhow!("startup did not become ready: {seen}\n{}", boot.stderr()),
        )?;
        Ok(())
    }

    fn published(&self, db: &mut postgres::Client) -> Result<Option<(i64, Value)>> {
        db.query_opt(
            "SELECT revision, state::text FROM config_active_state WHERE deployment_token = $1",
            &[&self.token],
        )?
        .map(|row| {
            let state: String = row.try_get(1)?;
            Ok((row.try_get(0)?, serde_json::from_str(&state)?))
        })
        .transpose()
    }

    fn wait_for_revision(
        &self,
        db: &mut postgres::Client,
        revision: i64,
        timeout: Duration,
    ) -> Result<Value> {
        self.wait_for_publication(db, revision, None, timeout)
    }

    fn wait_for_publication(
        &self,
        db: &mut postgres::Client,
        revision: i64,
        after_epoch: Option<i64>,
        timeout: Duration,
    ) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let row = match after_epoch {
                Some(epoch) => db
                    .query_opt(
                        "SELECT config.revision, config.state::text FROM config_active_state AS config
                         JOIN deployment_runtime AS runtime USING (deployment_token)
                         WHERE deployment_token = $1 AND runtime.fencing_epoch > $2
                           AND config.published_at >= runtime.epoch_updated_at",
                        &[&self.token, &epoch],
                    )?
                    .map(|row| -> Result<_> {
                        Ok((row.try_get(0)?, serde_json::from_str(row.try_get(1)?)?))
                    })
                    .transpose()?,
                None => self.published(db)?,
            };
            if let Some((seen, state)) = row.as_ref()
                && *seen == revision
            {
                return Ok(state.clone());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "active configuration did not publish revision {revision}, after epoch {after_epoch:?}; last revision: {:?}",
                row.as_ref().map(|(seen, _)| seen)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn disconnect_config_listener(db: &mut postgres::Client) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let connections = db.query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE datname = current_database() AND pid <> pg_backend_pid()
             AND state = 'idle' AND lower(btrim(query, '; ')) IN
                 ('listen gobby_config_changed', 'listen \"gobby_config_changed\"')",
            &[],
        )?;
        if connections.iter().any(|row| row.get::<_, bool>(0)) {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "configuration listener did not connect"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn active_config_publishes_boot_live_change_and_restart_adoption() -> Result<()> {
    let run = ready_database().context("active configuration test requires the isolated hub")?;
    let fixture = ConfigFixture::new(&run)?;
    let mut db = client(run.url())?;
    let initial = fixture.write(
        0,
        &[("test_mode", "true"), (LIVE, "false"), (RESTART, "2")],
        vec![(
            SECRET.to_owned(),
            SecretUpdate {
                plaintext: SENTINEL.to_owned(),
                name: Some("active_config_fixture".to_owned()),
                category: "general".to_owned(),
                description: None,
            },
        )],
    )?;
    db.execute(
        "INSERT INTO config_store (key, value, revision) VALUES ($1, '0.5', $2)",
        &[&REMOVED, &initial],
    )?;
    assert_eq!(
        db.execute(
            "UPDATE config_store SET is_secret = false WHERE key = $1",
            &[&SECRET]
        )?,
        1
    );
    assert!(fixture.published(&mut db)?.is_none());

    let mut first = boot(&fixture.root, "active-config-first");
    fixture.ready(&mut first)?;
    let (revision, state) = fixture.published(&mut db)?.with_context(|| {
        format!(
            "workerless boot publishes its configuration\n{}",
            first.stderr()
        )
    })?;
    assert_eq!(revision, initial);
    assert!(
        db.query_opt("SELECT key FROM config_store WHERE key = $1", &[&REMOVED])?
            .is_none()
    );
    assert!(
        db.query_one(
            "SELECT is_secret FROM config_store WHERE key = $1",
            &[&SECRET]
        )?
        .get::<_, bool>(0)
    );
    assert!(state["desired_overrides"].get(REMOVED).is_none());
    assert_eq!(state.as_object().map(serde_json::Map::len), Some(7));
    assert_eq!(state["desired_values"][LIVE], false);
    assert_eq!(state["active_values"][LIVE], false);
    assert_eq!(state["active_values"][RESTART], 2);
    assert_eq!(state["pending_restart_keys"], json!([]));
    assert!(state["failed_live_keys"].is_object());
    assert!(state["desired_overrides"].is_object());
    assert!(!state.to_string().contains(SENTINEL));
    for field in ["desired_bindings", "active_bindings"] {
        let binding = &state[field][SECRET];
        assert_eq!(binding["reference"], "$secret:active_config_fixture");
        let fingerprint = binding["fingerprint"]
            .as_str()
            .context("binding fingerprint")?;
        let sealed = binding["sealed"].as_str().context("sealed binding")?;
        let aad = format!("config-binding:{}:{SECRET}:{fingerprint}", fixture.token);
        let opened = fixture
            .runtime
            .block_on(fixture.store.open_sealed(sealed, aad.as_bytes()))?;
        assert!(
            opened == SENTINEL.as_bytes(),
            "sealed binding must open in its deployment domain"
        );
    }

    let port = fixture.root.ports.http;
    let auth = fixture.authorization()?;
    let (status, effective) =
        get_with_headers(port, EFFECTIVE, &auth).context("effective response")?;
    assert_eq!(status, 200);
    assert_eq!(effective["revision"], initial);
    assert_eq!(effective["config"][LIVE], "false");

    let changed = fixture.write(initial, &[(LIVE, "true"), (RESTART, "3")], Vec::new())?;
    assert_eq!(changed, initial + 1);
    let state = fixture.wait_for_revision(&mut db, changed, Duration::from_secs(10))?;
    assert_eq!(state["active_values"][LIVE], true);
    assert_eq!(state["desired_values"][RESTART], 3);
    assert_eq!(state["active_values"][RESTART], 2);
    assert_eq!(state["pending_restart_keys"], json!([RESTART]));
    let (status, effective) =
        get_with_headers(port, EFFECTIVE, &auth).context("updated effective response")?;
    assert_eq!(status, 200);
    assert_eq!(effective["revision"], changed);
    assert_eq!(effective["config"][LIVE], "true");

    disconnect_config_listener(&mut db)?;
    let caught_up = fixture.write(changed, &[(LIVE, "false")], Vec::new())?;
    assert_eq!(caught_up, changed + 1);
    let state = fixture.wait_for_revision(&mut db, caught_up, Duration::from_secs(40))?;
    assert_eq!(state["active_values"][LIVE], false);
    assert_eq!(state["active_values"][RESTART], 2);
    drop(first);

    let mut second = boot(&fixture.root, "active-config-restart");
    fixture.ready(&mut second)?;
    let (revision, state) = fixture
        .published(&mut db)?
        .context("restarted publication")?;
    assert_eq!(
        revision, caught_up,
        "restart adopts storage without incrementing revision"
    );
    assert_eq!(state["active_values"][RESTART], 3);
    assert_eq!(state["pending_restart_keys"], json!([]));
    Ok(())
}

#[test]
fn active_config_publishes_node_service_timeout_override() -> Result<()> {
    let run = ready_database().context("active configuration test requires the isolated hub")?;
    let fixture = ConfigFixture::new(&run)?;
    let mut db = client(run.url())?;
    let initial = fixture.write(0, &[("test_mode", "true")], Vec::new())?;

    let mut daemon = boot(&fixture.root, "active-config-node-service-timeout");
    fixture.ready(&mut daemon)?;
    let changed = fixture.write(initial, &[(SERVICE_COMMAND_TIMEOUT_KEY, "4")], Vec::new())?;
    assert_eq!(changed, initial + 1);

    let state = fixture.wait_for_revision(&mut db, changed, Duration::from_secs(10))?;
    let active_values = state["active_values"]
        .as_object()
        .context("active values")?;
    assert_eq!(
        service_command_timeout(Some(active_values))?,
        Duration::from_secs(4)
    );

    let auth = fixture.authorization()?;
    let (status, effective) = get_with_headers(fixture.root.ports.http, EFFECTIVE, &auth)
        .context("effective service timeout response")?;
    assert_eq!(status, 200);
    assert_eq!(effective["revision"], changed);
    assert_eq!(effective["config"][SERVICE_COMMAND_TIMEOUT_KEY], "4");
    Ok(())
}

#[test]
fn active_config_readmission_keeps_restart_values_pending() -> Result<()> {
    let run = ready_database().context("active configuration test requires the isolated hub")?;
    let fixture = ConfigFixture::new(&run)?;
    let mut db = client(run.url())?;
    let initial = fixture.write(
        0,
        &[("test_mode", "true"), (LIVE, "false"), (RESTART, "2")],
        Vec::new(),
    )?;
    let mut daemon = boot(&fixture.root, "active-config-readmission");
    fixture.ready(&mut daemon)?;
    let epoch: i64 = db
        .query_one(
            "SELECT fencing_epoch FROM deployment_runtime WHERE deployment_token = $1",
            &[&fixture.token],
        )?
        .get(0);

    let changed = fixture.write(initial, &[(LIVE, "true"), (RESTART, "3")], Vec::new())?;
    let state = fixture.wait_for_revision(&mut db, changed, Duration::from_secs(10))?;
    assert_eq!(state["active_values"][LIVE], true);
    assert_eq!(state["active_values"][RESTART], 2);
    let ended: bool = db
        .query_one(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE datname = current_database() AND application_name LIKE 'gobby-lease-v1:%'",
            &[],
        )?
        .get(0);
    assert!(
        ended,
        "the isolated daemon's lease connection must be ended"
    );

    // The old publication remains readable until the same child admits services again.
    let state = fixture
        .wait_for_publication(&mut db, changed, Some(epoch), Duration::from_secs(60))
        .with_context(|| {
            format!(
                "daemon did not republish under a new lease: {}",
                daemon.stderr()
            )
        })?;
    assert!(
        daemon.exited().is_none(),
        "the original child is still running"
    );
    assert_eq!(state["active_values"][LIVE], true);
    assert_eq!(state["desired_values"][RESTART], 3);
    assert_eq!(
        state["active_values"][RESTART], 2,
        "re-admission in the same process preserves the restart-only value"
    );
    assert_eq!(state["pending_restart_keys"], json!([RESTART]));
    Ok(())
}

#[test]
fn active_config_failed_first_write_keeps_daemon_ready_and_retries() -> Result<()> {
    let run = ready_database().context("active configuration test requires the isolated hub")?;
    let fixture = ConfigFixture::new(&run)?;
    let revision = fixture.write(0, &[("test_mode", "true"), (LIVE, "false")], Vec::new())?;
    let mut db = client(run.url())?;
    // The startup catalog check must see the real schema. SHARE permits reads but blocks writes.
    let set_lock_timeout: String = db
        .query_one(
            "SELECT format('ALTER DATABASE %I SET lock_timeout = %L', current_database(), '1s')",
            &[],
        )?
        .get(0);
    db.batch_execute(&set_lock_timeout)?;
    let mut blocker = client(run.url())?;
    let mut lock = blocker.transaction()?;
    lock.batch_execute("LOCK TABLE config_active_state IN SHARE MODE")?;
    let denied = client(run.url())?
        .execute(
            "INSERT INTO config_active_state (deployment_token, revision, state)
             VALUES ($1, $2, '{}'::jsonb)",
            &[&fixture.token, &revision],
        )
        .expect_err("fixture lock must refuse the publication write");
    assert_eq!(
        denied.code(),
        Some(&postgres::error::SqlState::LOCK_NOT_AVAILABLE)
    );

    let mut first = boot(&fixture.root, "active-config-retry");
    // Ready settles the first publication attempt. Keep the write fault in place until then.
    fixture.ready(&mut first)?;
    let failure =
        "could not publish the active configuration: active configuration storage is unavailable";
    assert!(
        first.stderr().contains(failure)
            || std::fs::read_to_string(fixture.root.path().join("logs/daemon.log"))
                .is_ok_and(|log| log.contains(failure)),
        "the first publication must fail while the fixture lock is held"
    );
    assert!(fixture.published(&mut db)?.is_none());
    let port = fixture.root.ports.http;
    let auth = fixture.authorization()?;
    let (status, response) = get_with_headers(port, EFFECTIVE, &auth)
        .context("effective response during publication failure")?;
    assert_eq!(status, 503);
    assert_eq!(response["error"]["code"], "runtime_unavailable");

    lock.rollback()?;
    let state = fixture.wait_for_revision(&mut db, revision, Duration::from_secs(40))?;
    assert_eq!(state["active_values"][LIVE], false);
    let (status, response) =
        get_with_headers(port, EFFECTIVE, &auth).context("effective response after retry")?;
    assert_eq!(status, 200);
    assert_eq!(response["revision"], revision);
    assert_eq!(response["config"][LIVE], "false");
    Ok(())
}

#[test]
fn active_config_worker_form_leaves_publication_to_the_worker() -> Result<()> {
    let run = ready_database().context("active configuration test requires the isolated hub")?;
    let fixture = ConfigFixture::new(&run)?;
    fixture.write(0, &[("test_mode", "true"), (LIVE, "false")], Vec::new())?;
    let program = fixture_path().with_file_name("rust_runner_serve_fixture");
    let name = "active-config-worker";
    let mut worker = boot_with(&fixture.root, name, &program, |_| {});
    wait_for_content_marker(&mut worker, &fixture.root, name, "backend-started")?;
    assert!(fixture.published(&mut client(run.url())?)?.is_none());
    Ok(())
}
