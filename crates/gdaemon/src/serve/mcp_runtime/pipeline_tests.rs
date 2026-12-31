use std::collections::BTreeMap;
use std::path::Path;

use gobby_core::family::lifecycle::StartFailure;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, config_channel};
use gobby_core::recovery_step::{RecoveryRegistry, RecoverySlot};

use super::{
    FamilyContext, RouteBackend, install_mcp_runtime, install_mcp_runtime_with_pipeline_cut,
};
use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::pipeline_host::{PipelineRuntime, recovery::FAMILY};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "pipeline_tests/mounted.rs"]
mod mounted;

fn parts(home: &Path, registry: RecoveryRegistry) -> ContextParts {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::default();
    extensions.insert(registry);
    ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }
}

fn failed(result: Result<ContextParts, StartFailure>) -> StartFailure {
    let Err(failure) = result else {
        panic!("pipeline startup must fail before publishing a partial runtime");
    };
    failure
}

#[tokio::test]
async fn default_serve_declines_the_pipeline_runtime_and_recovery() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let registry = RecoveryRegistry::default();
    let activation = activation_plan(FAMILIES, &BTreeMap::new());
    let parts = install_mcp_runtime(parts(home.path(), registry.clone()), &activation)
        .await
        .map_err(|failure| anyhow::anyhow!(failure.message))?;
    assert!(parts.extensions.get::<PipelineRuntime>().is_none());
    assert!(
        registry
            .freeze()
            .iter()
            .all(|step| step.slot != RecoverySlot::PipelineRecovery)
    );
    Ok(())
}

#[tokio::test]
async fn mismatched_pipeline_owner_refuses_serve_admission() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    for (backend, cut) in [(RouteBackend::Proxy, true), (RouteBackend::Native, false)] {
        let registry = RecoveryRegistry::default();
        let activation = activation_plan(FAMILIES, &BTreeMap::from([(FAMILY.to_owned(), backend)]));
        let startup = install_mcp_runtime_with_pipeline_cut(
            parts(home.path(), registry.clone()),
            &activation,
            |_| cut,
        )
        .await;
        let failure = failed(startup);
        assert_eq!(failure.family, FAMILY);
        assert!(failure.message.contains("cut"));
        assert!(
            registry
                .freeze()
                .iter()
                .all(|step| step.slot != RecoverySlot::PipelineRecovery)
        );
    }
    Ok(())
}

#[tokio::test]
async fn native_pipeline_owner_requires_complete_serving_dependencies() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let registry = RecoveryRegistry::default();
    let activation = activation_plan(
        FAMILIES,
        &BTreeMap::from([(FAMILY.to_owned(), RouteBackend::Native)]),
    );
    let startup = install_mcp_runtime_with_pipeline_cut(
        parts(home.path(), registry.clone()),
        &activation,
        |_| true,
    )
    .await;
    let failure = failed(startup);
    assert_eq!(failure.family, FAMILY);
    assert!(failure.message.contains("pool"));
    assert!(
        registry
            .freeze()
            .iter()
            .all(|step| step.slot != RecoverySlot::PipelineRecovery)
    );
    Ok(())
}
