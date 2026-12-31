//! The hub side of the subcommand, against an empty database on the isolated test hub.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use anyhow::{Result, anyhow};
use gobby_runtime::validation::candidate::Binding;
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;

use super::*;

#[test]
fn falkordb_install_resolves_only_valid_stored_credentials() -> Result<()> {
    let mut stored = StoredConfig {
        overrides: vec![(
            "databases.published_host".into(),
            Json::Str(" graph.example ".into()),
        )],
        bindings: BTreeMap::new(),
    };
    let generated = falkordb_install_config(&stored).map_err(anyhow::Error::msg)?;
    assert!(generated.generated);
    assert_eq!(generated.host, "graph.example");
    assert!(validate_falkordb_install_password(&generated.password).is_ok());

    let password_key = "databases.falkordb.password";
    stored.overrides.push((
        "databases.falkordb.port".into(),
        Json::Int(FALKOR_INSTALL_PORT.to_string()),
    ));
    assert_eq!(
        falkordb_install_config(&stored).err(),
        Some("Stored FalkorDB configuration requires a SecretStore password reference")
    );
    let reference = "$secret:fixture_falkordb";
    stored
        .overrides
        .push((password_key.into(), Json::Str(reference.into())));
    stored.bindings.insert(
        password_key.into(),
        Binding {
            reference: reference.into(),
            plaintext: None,
        },
    );
    assert_eq!(
        falkordb_install_config(&stored).err(),
        Some("The stored FalkorDB secret is missing")
    );
    let binding = stored
        .bindings
        .get_mut(password_key)
        .expect("fixture binding");
    binding.plaintext = Some("invalid password".into());
    assert!(falkordb_install_config(&stored).is_err());
    stored
        .bindings
        .get_mut(password_key)
        .expect("fixture binding")
        .plaintext = Some("fixture-secret".into());
    let reused = falkordb_install_config(&stored).map_err(anyhow::Error::msg)?;
    assert!(!reused.generated);
    assert!(reused.password == "fixture-secret");
    Ok(())
}

#[tokio::test]
async fn qdrant_install_reports_the_committed_published_url() -> Result<()> {
    let mut committed = None;
    let message = qdrant_install_message(async {
        let url = published_qdrant_url(Some("qdrant.fixture.invalid"), 16333)
            .map_err(|error| error.to_string())?;
        committed = Some(url.clone());
        Ok(url)
    })
    .await
    .map_err(|error| anyhow!(error))?;
    assert_eq!(
        committed.as_deref(),
        Some("http://qdrant.fixture.invalid:16333")
    );
    assert_eq!(
        message,
        "Qdrant installed successfully\n  URL: http://qdrant.fixture.invalid:16333\n\nRestart the daemon to apply: gobby restart"
    );
    Ok(())
}

#[tokio::test]
async fn qdrant_install_reports_unconfirmed_publication_as_an_error() {
    let result = qdrant_install_message(async { Err("fixture write failed".into()) }).await;
    let error = result.expect_err("a failed publication must not report success");
    assert!(error.starts_with("Qdrant started, but its hub configuration could not be confirmed."));
    assert!(error.contains("the same port"));
}

#[test]
fn a_singleton_that_cannot_be_claimed_is_an_error() {
    let home = tempfile::tempdir().expect("home");
    fs::create_dir(home.path().join("gobby.pid.lock")).expect("a directory in the lock's place");
    for require_owner in [false, true] {
        let error = apply(
            "postgresql://unused.invalid/gobby".into(),
            &home.path().join("gobby.pid"),
            require_owner,
        )
        .expect_err("the lock cannot be opened");
        assert!(
            error.starts_with("the daemon singleton could not be claimed: "),
            "{error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hub_is_migrated_and_read() -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || start_run_database(&guard)).await??;
    let home = tempfile::tempdir()?;
    let files_home = home.path().join("files");
    fs::create_dir(&files_home)?;
    let bootstrap = home.path().join("bootstrap.yaml");
    fs::write(
        &bootstrap,
        serde_json::to_string(&json!({
            "hub_backend": "postgres",
            "database_url": database.url(),
            "files_home": files_home,
        }))?,
    )?;
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;
    let hub = OperatorHub { home: home.path() };
    let done = |result: Result<(), String>| result.map_err(|error| anyhow!(error));

    // A daemon that holds the singleton keeps its schema.
    let pid_file = home.path().join("gobby.pid");
    let daemon = claim_pid_file(&pid_file, Role::Daemon)?;
    assert!(daemon.is_some());
    done(hub.apply_schema(false).await)?;
    let error = hub
        .apply_schema(true)
        .await
        .expect_err("the owner is required");
    assert!(error.starts_with("Hub schema apply needs the daemon singleton"));
    let error = hub.settings().await.expect_err("nothing was migrated");
    assert_eq!(error, "the hub's settings cannot be read");
    drop(daemon);

    done(hub.apply_schema(true).await)?;
    let pool = hub.pool().map_err(|error| anyhow!(error))?;
    let client = pool.get().await?;
    let personal: i64 = client
        .query_one(
            "SELECT count(*) FROM projects WHERE name = '_personal' AND deleted_at IS NULL",
            &[],
        )
        .await?
        .get(0);
    assert_eq!(personal, 1);

    client
        .execute(
            "INSERT INTO config_store (key, value) VALUES
             ('databases.qdrant.port', '7333'), ('databases.falkordb.host', '\"127.0.0.2\"'),
             ('ui.enabled', 'true')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[],
        )
        .await?;
    let settings = hub.settings().await.map_err(|error| anyhow!(error))?;
    assert_eq!(settings.get("databases.qdrant.port"), Some(&json!(7333)));
    assert_eq!(
        settings.get("databases.falkordb.host"),
        Some(&json!("127.0.0.2"))
    );
    assert!(!settings.contains_key("ui.enabled"));

    let secret = |name| hub.secret(name);
    assert_eq!(secret("falkor").await, Ok(None));
    SecretStore::new(pool.clone(), home.path().to_owned())
        .set_in("falkor", "fixture-value", "mcp_server", None, None)
        .await
        .map_err(|error| anyhow!("{error}"))?;
    assert_eq!(secret("falkor").await, Ok(Some("fixture-value".into())));
    Ok(())
}
