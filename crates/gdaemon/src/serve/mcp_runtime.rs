//! Bind native tools and their dependencies into the serving context.

use std::sync::Arc;

use gobby_core::{
    bootstrap::RouteBackend,
    family::{FamilyContext, lifecycle::ActivationEntry},
};

use super::hook_door;
use crate::{
    front_door::FrontDoorState,
    mcp::{self, surface::GatewayMount},
};

pub(super) struct McpBindHost(pub(super) String, pub(super) GatewayMount);

pub(crate) async fn install_mcp_runtime(
    parts: gobby_core::family::ContextParts,
    activation: &[ActivationEntry<FrontDoorState>],
) -> Result<gobby_core::family::ContextParts, gobby_core::family::lifecycle::StartFailure> {
    install_mcp_runtime_with_pipeline_cut(
        parts,
        activation,
        crate::pipeline_host::recovery::cut_active,
    )
    .await
}

async fn install_mcp_runtime_with_pipeline_cut(
    mut parts: gobby_core::family::ContextParts,
    activation: &[ActivationEntry<FrontDoorState>],
    _pipeline_cut: impl FnOnce(&FamilyContext) -> bool,
) -> Result<gobby_core::family::ContextParts, gobby_core::family::lifecycle::StartFailure> {
    // Start with the prepared handles. The final context also owns the runtime itself.
    let ctx = FamilyContext::new(gobby_core::family::ContextParts {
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
    });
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
    Ok(parts)
}

#[cfg(test)]
#[path = "mcp_runtime/pipeline_tests.rs"]
mod pipeline_tests;
