//! Model context lookup through the sessions adapter and an isolated test hub.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::config::exact_key_default;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::sessions_windows::{ALIASES_KEY, AiModelWindows};
use gobby_sessions::transcript_processing::ModelWindows;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

fn window_pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-windows-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn with_database(test: impl AsyncFnOnce(Arc<Pool>) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = super::fixture_database::migrated_database(&guard)?;
    let pool = window_pool(database.url())?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(test(pool));
    database.teardown()?;
    result
}

async fn insert_capability(pool: &Pool, provider: &str, model: &str, length: i32) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO provider_model_capabilities
             (provider, canonical_model, display_name, context_length, generation, provenance)
             VALUES ($1, $2, $2, $3, 1, '{}'::jsonb)",
            &[&provider, &model, &length],
        )
        .await?;
    Ok(())
}

async fn insert_metadata(pool: &Pool, model: &str, length: i32) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO model_metadata (model, context_length) VALUES ($1, $2)",
            &[&model, &length],
        )
        .await?;
    Ok(())
}

#[test]
fn context_window_reads_provider_capability() -> Result<()> {
    with_database(async |pool| {
        insert_capability(&pool, "droid", "synthetic-window-model", 200_000).await?;
        let windows = AiModelWindows::new(pool, None);
        assert_eq!(
            windows
                .context_window("droid", "synthetic-window-model")
                .await,
            Some(200_000),
        );
        Ok(())
    })
}

#[test]
fn context_window_reads_configured_alias_target() -> Result<()> {
    with_database(async |pool| {
        insert_metadata(&pool, "vendor/x", 131_072).await?;
        let configured = json!([{
            "provider": " Droid ",
            "provider_model_id": " Custom-X ",
            "openrouter_model_id": "vendor/x",
        }]);
        let windows = AiModelWindows::new(pool, Some(&configured));
        assert_eq!(
            windows.context_window("droid", "custom-x").await,
            Some(131_072)
        );
        assert_eq!(
            windows.aliases(),
            &BTreeMap::from([(("droid".into(), "custom-x".into()), "vendor/x".into())]),
        );
        Ok(())
    })
}

#[test]
fn context_window_reads_the_model_family_as_provider() -> Result<()> {
    with_database(async |pool| {
        insert_capability(&pool, "claude", "synthetic-family-model", 160_000).await?;
        let windows = AiModelWindows::new(pool, None);
        assert_eq!(
            windows
                .context_window("claude", "synthetic-family-model")
                .await,
            Some(160_000),
        );
        Ok(())
    })
}

#[test]
fn context_window_is_unknown_for_missing_rows() -> Result<()> {
    with_database(async |pool| {
        let windows = AiModelWindows::new(pool, None);
        assert_eq!(
            windows
                .context_window("droid", "synthetic-missing-model")
                .await,
            None
        );
        Ok(())
    })
}

#[test]
fn context_window_falls_through_zero_capability_to_metadata() -> Result<()> {
    with_database(async |pool| {
        insert_capability(&pool, "droid", "synthetic-fallback-model", 0).await?;
        insert_metadata(&pool, "synthetic-fallback-model", 98_304).await?;
        let windows = AiModelWindows::new(pool, None);
        assert_eq!(
            windows
                .context_window("droid", "synthetic-fallback-model")
                .await,
            Some(98_304),
        );
        Ok(())
    })
}

fn contract_aliases() -> Result<BTreeMap<(String, String), String>> {
    let rows = exact_key_default(ALIASES_KEY)
        .and_then(Value::as_array)
        .context("the model metadata alias contract defaults to an array")?;
    assert_eq!(rows.len(), 4);
    rows.iter()
        .map(|row| {
            assert_eq!(row["provider"], "droid");
            let model = row["provider_model_id"]
                .as_str()
                .context("provider model ID")?;
            let target = row["openrouter_model_id"]
                .as_str()
                .context("OpenRouter model ID")?;
            Ok((("droid".to_owned(), model.to_owned()), target.to_owned()))
        })
        .collect()
}

// A lazy pool can be passed to the alias constructor without a database or a socket.
const UNUSED_DATABASE: &str = "postgresql://test@127.0.0.1:1/test";

#[test]
fn aliases_default_to_the_exact_contract_rows() -> Result<()> {
    let windows = AiModelWindows::new(window_pool(UNUSED_DATABASE)?, None);
    assert_eq!(windows.aliases(), &contract_aliases()?);
    Ok(())
}

#[test]
fn aliases_respect_an_explicit_empty_list() -> Result<()> {
    let windows = AiModelWindows::new(window_pool(UNUSED_DATABASE)?, Some(&json!([])));
    assert!(windows.aliases().is_empty());
    Ok(())
}

#[test]
fn aliases_respect_explicit_null() -> Result<()> {
    let windows = AiModelWindows::new(window_pool(UNUSED_DATABASE)?, Some(&Value::Null));
    assert!(windows.aliases().is_empty());
    Ok(())
}

#[test]
fn aliases_fall_back_to_defaults_for_unparseable_values() -> Result<()> {
    let expected = contract_aliases()?;
    for configured in [
        json!("not an alias list"),
        json!([{"provider":"droid", "provider_model_id":"missing-target"}]),
    ] {
        let windows = AiModelWindows::new(window_pool(UNUSED_DATABASE)?, Some(&configured));
        assert_eq!(windows.aliases(), &expected, "configured: {configured}");
    }
    Ok(())
}
