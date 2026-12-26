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
