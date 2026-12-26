//! The hub side of the subcommand, against a migrated database on the isolated test hub.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::*;
use crate::native_pools;

const HOST: &str = "hub.example.ts.net";

async fn migrated() -> Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let schema = schema_identity();
        start_migrated_run_database(
            &guard,
            schema.runner_protocol_version,
            &schema.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    Ok(database)
}

async fn settings(client: &Client) -> Result<BTreeMap<String, Value>> {
    let rows = client
        .query(
            "SELECT key, value FROM config_store WHERE key LIKE 'databases.%'",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let value: String = row.get(1);
            Ok((row.get(0), serde_json::from_str(&value)?))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn endpoints_and_the_secret_are_stored_in_the_hub() -> Result<()> {
    let database = migrated().await?;
    let home = tempfile::tempdir()?;
    let bootstrap = home.path().join("bootstrap.yaml");
    fs::write(
        &bootstrap,
        json!({
            "hub_backend": "postgres",
            "database_url": database.url(),
            "files_home": home.path().join("files"),
        })
        .to_string(),
    )?;
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    tokio::spawn(connection);
    let set_port = async |value: &str| {
        client
            .execute(
                "INSERT INTO config_store (key, value) VALUES ('databases.qdrant.port', $1)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&value],
            )
            .await
    };
    let hub = DatastoreHub { home: home.path() };

    // A stored port that is no port changes nothing.
    set_port("\"x\"").await?;
    let before = settings(&client).await?;
    assert_eq!(
        hub.publish_endpoints(HOST).await,
        Err("stored datastore port is invalid".to_owned())
    );
    assert_eq!(settings(&client).await?, before);

    set_port("7333").await?;
    hub.publish_endpoints(HOST)
        .await
        .map_err(|error| anyhow!(error))?;
    let stored = settings(&client).await?;
    assert_eq!(stored["databases.published_host"], HOST);
    assert_eq!(
        stored["databases.qdrant.url"],
        format!("http://{HOST}:7333")
    );
    assert_eq!(stored["databases.falkordb.host"], HOST);

    let pool = Arc::new(native_pools::build_serve(database.url())?);
    let secrets = SecretStore::new(pool, home.path().to_owned());
    for password in ["first-fixture-password", "second-fixture-password"] {
        hub.store_password(password)
            .await
            .map_err(|error| anyhow!(error))?;
        let secret = secrets.secret("falkordb_password").await;
        assert_eq!(
            secret.map_err(|error| anyhow!("{error}"))?.as_deref(),
            Some(password)
        );
        let stored = settings(&client).await?;
        assert_eq!(
            stored["databases.falkordb.password"],
            "$secret:falkordb_password"
        );
        assert_eq!(stored["databases.falkordb.host"], HOST);
        assert_eq!(stored["databases.falkordb.port"], 16379);
        assert!(!format!("{stored:?}").contains(password));
    }
    Ok(())
}

/// A home in `root` whose bootstrap file names the hub at `url`.
fn home_at(root: &Path, url: &str) -> Result<PathBuf> {
    let home = root.join("home");
    fs::create_dir_all(home.join("services"))?;
    let bootstrap = home.join("bootstrap.yaml");
    let settings = json!({
        "hub_backend": "postgres",
        "database_url": url,
        "files_home": root.join("files"),
    });
    fs::write(&bootstrap, settings.to_string())?;
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;
    Ok(home)
}

/// The success lines are Python's, so none of them holds a password.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_action_says_what_comes_next() -> Result<()> {
    const COMPOSE: &str = "services:\n  postgres:\n    profiles: [postgres, all]\n";
    let database = migrated().await?;
    let cancel = CancelSignal::new();

    // `docker` is a script in the test's directory, the only one on PATH.
    let shared = tempfile::tempdir()?;
    let home = home_at(shared.path(), database.url())?;
    let assets = shared.path().join("assets");
    fs::create_dir_all(assets.join("postgres-pgsearch"))?;
    fs::write(assets.join("docker-compose.services.yml"), COMPOSE)?;
    fs::write(home.join("services/docker-compose.yml"), COMPOSE)?;
    fs::write(
        assets.join("postgres-pgsearch/version.json"),
        r#"{"pg_search_version": "0.23.4", "pg_search_sha256": "abc"}"#,
    )?;
    let docker = shared.path().join("docker");
    fs::write(&docker, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755))?;
    let environment = ProviderEnvironment::from([("PATH".into(), shared.path().into())]);
    let falkordb = Action::RotatePassword {
        service: Service::Falkordb,
    };
    let falkordb = perform(falkordb, &home, &environment, &cancel).await;
    let expose = Action::Expose {
        assets,
        bind: "127.0.0.1".to_owned(),
        host: HOST.to_owned(),
    };
    let expose = perform(expose, &home, &environment, &cancel).await;

    // The PostgreSQL rotation changes a role of its own.
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    tokio::spawn(connection);
    let role = format!("rotate_{}", Uuid::new_v4().simple());
    let mut url = reqwest::Url::parse(database.url())?;
    let changed = url.set_username(&role).and(url.set_password(Some("first")));
    changed.map_err(|()| anyhow!("the test hub's URL takes no account"))?;
    let own = tempfile::tempdir()?;
    let home = home_at(own.path(), url.as_str())?;
    client
        .batch_execute(&format!("CREATE ROLE {role} LOGIN PASSWORD 'first'"))
        .await?;
    let postgres = Action::RotatePassword {
        service: Service::Postgres,
    };
    let postgres = perform(postgres, &home, &ProviderEnvironment::new(), &cancel).await;
    client.batch_execute(&format!("DROP ROLE {role}")).await?;

    let line = |text: &str| Ok(text.to_owned());
    assert_eq!(
        [falkordb, expose, postgres],
        [
            line("Run `gobby restart` to apply the new falkordb password."),
            line("Datastores exposed on 127.0.0.1; clients use hub.example.ts.net"),
            line("Run `gobby restart` to apply the new postgres password."),
        ]
    );
    Ok(())
}
