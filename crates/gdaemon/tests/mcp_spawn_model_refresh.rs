//! A launch refreshes the provider catalog once before it refuses a model.

use std::sync::atomic::Ordering;

use super::*;
use crate::mcp_spawn_capabilities::{ListedModels, published};

/// Codex, the fixture's provider, starts without the requested model.
async fn catalogs(
    pool: &Arc<Pool>,
    claude_model: &'static str,
) -> (CapabilityCoordinator, Arc<ListedModels>) {
    published(
        pool,
        ("codex", &["older-model"]),
        ("claude", &[claude_model]),
    )
    .await
}

fn install(io: &FakeIo, coordinator: CapabilityCoordinator) {
    assert!(
        io.capabilities.set(coordinator).is_ok(),
        "one coordinator per fixture"
    );
}

#[test]
fn a_model_published_by_the_refresh_launches() -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, io, _, _| {
        let (coordinator, codex) = catalogs(pool, "claude-model").await;
        install(io, coordinator);
        codex.list(&["older-model", "synthetic-model"]);

        let answer = call(registry, PARENT, spawn_arguments()).await?;

        assert_eq!(answer["success"], true, "{answer}");
        wait_for_status(pool, read_id(&answer, "run_id"), "running").await?;
        assert_eq!(io.hub.load(Ordering::SeqCst), 1);
        assert_eq!(codex.refreshes(), 1);
        Ok(())
    })
}

#[test]
fn a_model_still_missing_after_the_refresh_is_refused_without_a_launch() -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, io, _, _| {
        let (coordinator, codex) = catalogs(pool, "claude-model").await;
        install(io, coordinator);
        let before = launch_rows(pool).await?;

        let answer = call(registry, PARENT, spawn_arguments()).await?;

        assert_eq!(
            answer,
            json!({
                "success": false,
                "error_code": "incompatible_model_provider",
                "error": "Model 'synthetic-model' is not supported by provider 'codex'.",
                "model": "synthetic-model",
                "provider": "codex",
            })
        );
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        assert_eq!(codex.refreshes(), 1);
        Ok(())
    })
}

#[test]
fn a_declined_refresh_keeps_the_refusal_and_names_the_serving_provider() -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, io, _, _| {
        let (coordinator, codex) = catalogs(pool, "synthetic-model").await;
        // This refresh starts the cooldown, so the launch cannot get another one.
        assert!(coordinator.refresh_provider("codex").await);
        install(io, coordinator);
        codex.list(&["older-model", "synthetic-model"]);
        let before = launch_rows(pool).await?;

        let answer = call(registry, PARENT, spawn_arguments()).await?;

        assert_eq!(
            answer,
            json!({
                "success": false,
                "error_code": "incompatible_model_provider",
                "error": "Model 'synthetic-model' is not supported by provider 'codex'. \
                          Providers that serve this model: claude.",
                "model": "synthetic-model",
                "provider": "codex",
                "compatible_providers": ["claude"],
            })
        );
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        assert_eq!(io.recollections.load(Ordering::SeqCst), 1);
        assert_eq!(codex.refreshes(), 1);
        Ok(())
    })
}

#[test]
fn a_model_changed_during_the_refresh_is_not_launched_unchecked() -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, io, _, _| {
        let (coordinator, codex) = catalogs(pool, "claude-model").await;
        install(io, coordinator);
        let switch = (Arc::clone(pool), "unchecked-model");
        assert!(io.model_switch.set(switch).is_ok());
        codex.list(&["older-model", "synthetic-model"]);
        let before = launch_rows(pool).await?;

        let answer = call(registry, PARENT, spawn_arguments()).await?;

        assert_eq!(
            answer,
            json!({
                "success": false,
                "error": "Spawn authority or checkout changed during admission",
            })
        );
        assert_eq!(launch_rows(pool).await?, before);
        assert_eq!(io.hub.load(Ordering::SeqCst), 0);
        Ok(())
    })
}

#[test]
fn a_provider_without_a_catalog_launches_without_a_refresh() -> Result<()> {
    fixture(FakeIo::default(), async |pool, registry, io| {
        let answer = call(registry, PARENT, spawn_arguments()).await?;

        assert_eq!(answer["success"], true, "{answer}");
        wait_for_status(pool, read_id(&answer, "run_id"), "running").await?;
        assert_eq!(io.hub.load(Ordering::SeqCst), 1);
        assert_eq!(io.recollections.load(Ordering::SeqCst), 0);
        Ok(())
    })
}
