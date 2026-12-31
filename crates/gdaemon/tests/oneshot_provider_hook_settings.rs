//! Isolated-hub coverage for the provider hook installer's settings reader.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use assert_cmd::Command;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_runtime::config_write::{ConfigWrite, commit};
use gobby_runtime::json;
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::ConfigPatch;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use super::fixture_database::migrated_database;

#[test]
fn provider_hook_settings_reads_defaults_and_native_overrides() -> Result<()> {
    let hub_url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&hub_url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let home = tempfile::tempdir()?;
    let url = database.url();
    let bootstrap = home.path().join("bootstrap.yaml");
    fs::write(
        &bootstrap,
        format!("mode: standalone\ndatabase_url: {url}\n"),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;
    }

    let expected_defaults = json!({
        "provider_timeout": 120,
        "hold_answer_margin_seconds": 30.0,
    });
    assert_eq!(read_settings(home.path(), url)?, expected_defaults);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(write_overrides(home.path(), url))?;
    let expected_overrides = json!({
        "provider_timeout": 73,
        "hold_answer_margin_seconds": 1.25,
    });
    assert_eq!(read_settings(home.path(), url)?, expected_overrides);

    let refused = settings_command(home.path(), url)?
        .env("GOBBY_AGENT_API_TOKEN", "fixture-agent-token")
        .output()?;
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty());
    assert!(refused.stderr == b"Error: Provider hook settings require a local operator.\n");
    Ok(())
}

async fn write_overrides(home: &Path, url: &str) -> Result<()> {
    let pool = Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-provider-hook-settings-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let store = SecretStore::new(pool.clone(), home.to_path_buf());
    let revision = pool
        .get()
        .await?
        .query_one("SELECT revision FROM config_state", &[])
        .await?
        .try_get("revision")?;
    let patch = ConfigPatch {
        values: vec![
            ("hooks.provider_timeout".into(), json::parse(b"73")?),
            (
                "hooks.hold_answer_margin_seconds".into(),
                json::parse(b"1.25")?,
            ),
        ],
        unset: BTreeSet::new(),
        secrets: Vec::new(),
    };
    commit(
        &pool,
        &store,
        &ConfigWrite {
            patch: &patch,
            expected_revision: revision,
            source: "user",
            allow_internal: false,
            namespace: None,
        },
    )
    .await?;
    Ok(())
}

fn read_settings(home: &Path, url: &str) -> Result<Value> {
    let result = settings_command(home, url)?.output()?;
    assert_eq!(result.status.code(), Some(0), "settings reader exit status");
    Ok(serde_json::from_slice(&result.stdout)?)
}

fn settings_command(home: &Path, url: &str) -> Result<Command> {
    let mut command = Command::cargo_bin("gdaemon")?;
    command
        .arg("provider-hook-settings")
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_DATABASE_URL", url)
        .env("DATABASE_URL", url)
        .env("GOBBY_TEST_PROTECT", "1")
        .timeout(Duration::from_secs(15));
    Ok(command)
}
