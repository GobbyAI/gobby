//! The context window of a chat's model.
use gobby_chat::hosts::claude::ports::ClaudePort;

use super::*;

#[tokio::test]
async fn an_override_wins_over_a_known_window() -> Result<()> {
    let hub = Hub::open().await?;
    assert_eq!(hub.port.context_window("claude-fixture-a").await, None);
    hub.pool()
        .get()
        .await?
        .batch_execute(
            "INSERT INTO provider_model_capabilities \
             (provider, canonical_model, display_name, context_length, generation, provenance) \
             VALUES ('claude', 'claude-fixture-a', 'a', 200000, 1, '{}'), \
                    ('claude', 'claude-fixture-b', 'b', 300000, 1, '{}'); \
             INSERT INTO config_store (key, value) \
             VALUES ('context_window_overrides.fixture-b', '1000');",
        )
        .await?;
    for (model, window) in [
        ("claude-fixture-a", Some(200_000)),
        ("claude-fixture-b", Some(1_000)),
        ("Claude-Fixture-B", Some(1_000)),
        ("claude-fixture-b[1m]", Some(1_000_000)),
        ("claude-unknown", None),
    ] {
        let found = hub.port.context_window(model).await;
        assert_eq!(found, window, "{model}");
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_read_gives_no_window() -> Result<()> {
    let root = tempfile::tempdir()?;
    let port = port(root.path(), no_database()?, Uuid::new_v4());
    assert_eq!(port.context_window("claude-fixture").await, None);
    Ok(())
}
