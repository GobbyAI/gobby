//! The model a hook payload reports, as the provider catalog names it
//! (`_model_observation.py:21-42`). Every owner of [`super::native::SessionStartRuntime`]
//! resolves through this one function.

use gobby_ai::providers::capabilities::read_provider_catalog;
use gobby_core::admission::py_strip;
use gobby_core::postgres_pool::Pool;
use gobby_workflows::event::SessionSource;

/// The canonical model behind `reported`, or `None` when it names no model. A name the catalog
/// does not know is kept only when it holds a hyphen: every model id has one and no bare alias
/// does, so an unresolved alias is never stored. The catalog is the source's own provider
/// (`event.source.value`), and a failed read falls back to the hyphen rule.
pub async fn resolve_reported_model(
    pool: &Pool,
    source: SessionSource,
    reported: &str,
) -> Option<String> {
    let model = py_strip(reported);
    if model.is_empty() {
        return None;
    }
    let provider = source.as_str();
    let canonical = match read_provider_catalog(pool, provider).await {
        Ok(catalog) => catalog.and_then(|catalog| {
            catalog
                .find_model(model)
                .map(|found| found.model.canonical_model.clone())
        }),
        Err(error) => {
            tracing::debug!(provider, %error, "model catalog lookup failed");
            None
        }
    };
    canonical.or_else(|| model.contains('-').then(|| model.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gobby_core::postgres_pool::PoolSettings;

    use super::*;
    use crate::hook_handlers::test_support::with_hook_database;

    const CATALOG: &str = "
        INSERT INTO provider_model_capabilities
            (provider, canonical_model, display_name, aliases, generation, provenance)
        VALUES ('claude', 'synthetic-model-1', 'Synthetic', '[\"synth\"]', 1, '{}')";

    /// Resolves each name against the catalog and compares the answers.
    fn resolves(source: SessionSource, names: &[(&str, Option<&str>)]) -> anyhow::Result<()> {
        with_hook_database(async |pool| {
            pool.get().await?.batch_execute(CATALOG).await?;
            for (reported, expected) in names {
                let resolved = resolve_reported_model(&pool, source, reported).await;
                assert_eq!(resolved.as_deref(), *expected, "{reported:?}");
            }
            Ok(())
        })
    }

    #[test]
    fn a_catalog_name_or_alias_gives_the_canonical_model() -> anyhow::Result<()> {
        let canonical = Some("synthetic-model-1");
        resolves(
            SessionSource::Claude,
            &[
                ("synthetic-model-1", canonical),
                ("synth", canonical),
                (" synth ", canonical),
            ],
        )
    }

    #[test]
    fn an_unknown_name_with_a_hyphen_is_kept() -> anyhow::Result<()> {
        resolves(
            SessionSource::Claude,
            &[(" other-model-2 ", Some("other-model-2"))],
        )
    }

    /// The alias belongs to another provider's catalog, so this source does not know it.
    #[test]
    fn a_name_that_is_no_model_id_gives_nothing() -> anyhow::Result<()> {
        resolves(
            SessionSource::Codex,
            &[("synth", None), ("default", None), ("", None), ("  ", None)],
        )
    }

    #[tokio::test]
    async fn a_failed_catalog_read_falls_back_to_the_hyphen_rule() -> anyhow::Result<()> {
        let unreachable = Pool::build(
            "postgresql://fixture@127.0.0.1:1/fixture",
            PoolSettings {
                // The native pool share needs two connections; port 1 still refuses each.
                max_size: 2,
                application_name: "gobby-gdaemon-reported-model-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )?;
        for (reported, expected) in [
            ("synthetic-model-1", Some("synthetic-model-1")),
            ("synth", None),
        ] {
            let resolved =
                resolve_reported_model(&unreachable, SessionSource::Claude, reported).await;
            assert_eq!(resolved.as_deref(), expected, "{reported:?}");
        }
        Ok(())
    }
}
