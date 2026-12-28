use std::collections::BTreeSet;
use std::sync::Arc;

use gobby_core::grant::deployment_token;
use gobby_runtime::config_write::{ConfigWrite, commit};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::{ConfigPatch, SecretUpdate};

use super::*;

const EFFECTIVE: &str = "/api/config/effective";
const LIVE: &str = "indexing.respect_gitignore";
const RESTART: &str = "database_concurrency.native_pool_share";
const SECRET: &str = "databases.qdrant.api_key";
const SENTINEL: &str = "fixture-only-active-binding-27559";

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
                application_name: "gobby-active-config-fixture".into(),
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
        let deadline = Instant::now() + timeout;
        loop {
            let row = self.published(db)?;
            if let Some((seen, state)) = row.as_ref()
                && *seen == revision
            {
                return Ok(state.clone());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "active configuration did not publish revision {revision}; last revision: {:?}",
                row.as_ref().map(|(seen, _)| seen)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[test]
fn active_config_publishes_boot_live_change_and_restart_adoption() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let fixture = ConfigFixture::new(&run)?;
    let mut db = client(run.url())?;
    let initial = fixture.write(
        0,
        &[("test_mode", "true"), (LIVE, "false"), (RESTART, "2")],
        vec![(
            SECRET.to_owned(),
            SecretUpdate {
                plaintext: SENTINEL.to_owned(),
                name: Some("active-config-fixture".to_owned()),
                category: "general".to_owned(),
                description: None,
            },
        )],
    )?;
    assert!(fixture.published(&mut db)?.is_none());

    let mut first = boot(&fixture.root, "active-config-first");
    fixture.ready(&mut first)?;
    let (revision, state) = fixture
        .published(&mut db)?
        .context("workerless boot publishes its configuration")?;
    assert_eq!(revision, initial);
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
        assert_eq!(binding["reference"], "$secret:active-config-fixture");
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
    drop(first);

    let mut second = boot(&fixture.root, "active-config-restart");
    fixture.ready(&mut second)?;
    let (revision, state) = fixture
        .published(&mut db)?
        .context("restarted publication")?;
    assert_eq!(
        revision, changed,
        "restart adopts storage without incrementing revision"
    );
    assert_eq!(state["active_values"][RESTART], 3);
    assert_eq!(state["pending_restart_keys"], json!([]));
    Ok(())
}

#[test]
fn active_config_failed_first_write_keeps_daemon_ready_and_retries() -> Result<()> {
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let fixture = ConfigFixture::new(&run)?;
    let revision = fixture.write(0, &[("test_mode", "true"), (LIVE, "false")], Vec::new())?;
    let mut db = client(run.url())?;
    db.batch_execute(
        "CREATE FUNCTION reject_test_publish() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'fixture rejects active publication'; END;
         $$;
         CREATE TRIGGER reject_test_publish BEFORE INSERT OR UPDATE ON config_active_state
         FOR EACH ROW EXECUTE FUNCTION reject_test_publish();",
    )?;

    let mut first = boot(&fixture.root, "active-config-retry");
    fixture.ready(&mut first)?;
    assert!(fixture.published(&mut db)?.is_none());
    let port = fixture.root.ports.http;
    let auth = fixture.authorization()?;
    let (status, response) = get_with_headers(port, EFFECTIVE, &auth)
        .context("effective response during publication failure")?;
    assert_eq!(status, 503);
    assert_eq!(response["error"]["code"], "runtime_unavailable");

    db.batch_execute("DROP TRIGGER reject_test_publish ON config_active_state")?;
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
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let fixture = ConfigFixture::new(&run)?;
    fixture.write(0, &[("test_mode", "true"), (LIVE, "false")], Vec::new())?;
    let program = fixture_path().with_file_name("rust_runner_serve_fixture");
    let mut worker = boot_with(&fixture.root, "active-config-worker", &program, |_| {});
    let marker = fixture.root.path().join("backend-started");
    let deadline = Instant::now() + BOOT_WAIT;
    while !marker.is_file() && worker.exited().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        marker.is_file(),
        "the worker form must reach worker spawn: {}",
        worker.stderr()
    );
    assert!(fixture.published(&mut client(run.url())?)?.is_none());
    Ok(())
}
