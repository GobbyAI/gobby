//! Bind native tools and their dependencies into the serving context.

use std::sync::Arc;

use gobby_core::{
    bootstrap::RouteBackend,
    family::{
        ContextParts, FamilyContext,
        lifecycle::{ActivationEntry, StartFailure},
    },
};

use super::hook_door;
use crate::{
    front_door::FrontDoorState,
    mcp::{self, surface::GatewayMount},
    pipeline_host::recovery::FAMILY as PIPELINES,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "mcp_runtime/pipelines.rs"]
mod pipelines;

pub(super) struct McpBindHost(pub(super) String, pub(super) GatewayMount);

pub(crate) async fn install_mcp_runtime(
    parts: gobby_core::family::ContextParts,
    activation: &[ActivationEntry<FrontDoorState>],
) -> Result<gobby_core::family::ContextParts, gobby_core::family::lifecycle::StartFailure> {
    install_runtime(parts, activation, pipeline_route_is_native(activation)).await
}

#[cfg(test)]
async fn install_mcp_runtime_with_pipeline_cut(
    parts: ContextParts,
    activation: &[ActivationEntry<FrontDoorState>],
    pipeline_cut: impl FnOnce(&FamilyContext) -> bool,
) -> Result<ContextParts, StartFailure> {
    let native_pipelines =
        pipeline_runtime_owner(activation, pipeline_cut(&serving_context(&parts)))?;
    install_runtime(parts, activation, native_pipelines).await
}

async fn install_runtime(
    mut parts: ContextParts,
    activation: &[ActivationEntry<FrontDoorState>],
    native_pipelines: bool,
) -> Result<ContextParts, StartFailure> {
    let ctx = serving_context(&parts);
    gobby_workflows::registry::bind_export_home(&ctx);
    mcp::registry_hook::fill_native_tools(&ctx);
    if activation.iter().any(|entry| {
        entry.family.name() == "ai-embedding-switch" && entry.backend == RouteBackend::Native
    }) {
        super::embedding_generation::switch::install(&ctx, &mut parts.extensions);
    }
    if activation
        .iter()
        .any(|entry| entry.family.name() == "memory" && entry.backend == RouteBackend::Native)
    {
        super::embedding_generation::production::install(&ctx, &mut parts.extensions);
    }
    let native_chat = activation
        .iter()
        .any(|entry| entry.family.name() == "chat" && entry.backend == RouteBackend::Native);
    hook_door::install(&ctx, &mut parts, native_chat)
        .await
        .map_err(|error| gobby_core::family::lifecycle::StartFailure {
            family: "chat",
            message: error.to_string(),
            relaunch_could_clear: false,
            public_reason: None,
        })?;
    if let Some(host) = ctx.extension::<McpBindHost>()
        && host.1 == GatewayMount::Native
    {
        let runtime =
            mcp::runtime::start(&ctx, &host.0, host.1, mcp::runtime::tailscale_node_name()).await;
        parts.extensions.insert(runtime);
    }
    if native_pipelines {
        if parts.serve_pool.is_none() {
            return Err(pipeline_start_failure(
                "native pipeline runtime requires the shared serve pool",
            ));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pipelines::install(&mut parts).await?;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return Err(pipeline_start_failure(
            "native pipeline runtime requires a supported terminal host",
        ));
    }
    Ok(parts)
}

#[cfg(test)]
fn pipeline_runtime_owner(
    activation: &[ActivationEntry<FrontDoorState>],
    recovery_cut: bool,
) -> Result<bool, StartFailure> {
    let native = pipeline_route_is_native(activation);
    if native != recovery_cut {
        return Err(pipeline_start_failure(
            "pipeline runtime owner mismatch between the family route and recovery cut",
        ));
    }
    Ok(native)
}

fn pipeline_route_is_native(activation: &[ActivationEntry<FrontDoorState>]) -> bool {
    activation
        .iter()
        .any(|entry| entry.family.name() == PIPELINES && entry.backend == RouteBackend::Native)
}

fn serving_context(parts: &ContextParts) -> FamilyContext {
    FamilyContext::new(ContextParts {
        publisher: Arc::clone(&parts.publisher),
        backend: parts.backend.clone(),
        lease: parts.lease.clone(),
        budget: parts.budget.clone(),
        serve_pool: parts.serve_pool.clone(),
        config: parts.config.clone(),
        home: parts.home.clone(),
        degraded: Default::default(),
        config_publisher: Arc::clone(&parts.config_publisher),
        startup: parts.startup.clone(),
        extensions: parts.extensions.clone(),
    })
}

fn pipeline_start_failure(message: &str) -> StartFailure {
    StartFailure {
        family: PIPELINES,
        message: message.to_owned(),
        relaunch_could_clear: false,
        public_reason: None,
    }
}

#[cfg(test)]
#[path = "mcp_runtime/pipeline_tests.rs"]
mod pipeline_tests;
