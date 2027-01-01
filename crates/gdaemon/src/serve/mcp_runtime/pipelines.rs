use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::completion_wait::CompletionWaiter;
use gobby_agents::messaging::{Mailbox, WakeDispatcher};
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_core::bootstrap::runtime_bootstrap_path;
use gobby_core::daemon_url::daemon_url_at;
use gobby_core::family::{ConfigEpoch, ContextParts, lifecycle::StartFailure};
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres_pool::{RowError, TransactionError};
use gobby_pipelines::executor::{ConfigSource, PipelineConfig};
use gobby_pipelines::http::executions::PipelineExecutions;
use gobby_pipelines::mcp::executions::RunControlSlot;
use gobby_pipelines::render::StepRenderer;
use gobby_workflows::templates::Templates;
use tokio::sync::watch;

use super::{pipeline_start_failure, serving_context};
use crate::agent_tools::MailboxFacts;
use crate::front_door::hook_execution::lanes::LaneHandles;
use crate::hook_webhooks::DnsResolver;
use crate::mcp::cancel::CallEntry;
use crate::mcp::rest::NoUpstream;
use crate::mcp::runtime::NativeRuntime;
use crate::periodic::unhealthy_agents::{held_terminals, sweep_owners};
use crate::pipeline_host::{
    NativeRuntimePorts, PipelineRunServices, PipelineRuntime, TerminalSpawnHold, WebhookSettings,
    events::PipelineEventHost,
};
use crate::run_terminal::RunTerminals;

pub(super) async fn install(parts: &mut ContextParts) -> Result<(), StartFailure> {
    let context = serving_context(parts);
    let missing = |dependency| {
        pipeline_start_failure(&format!("native pipeline runtime requires {dependency}"))
    };
    let pool = context
        .serve_pool()
        .ok_or_else(|| missing("the shared serve pool"))?;
    context
        .extension::<CompletionWaiter>()
        .ok_or_else(|| missing("the shared completion waiter"))?;
    let lanes = context
        .extension::<LaneHandles>()
        .ok_or_else(|| missing("the shared hook lanes"))?;
    let delivery = context
        .extension::<Arc<dyn CompletionDelivery>>()
        .ok_or_else(|| missing("the shared completion delivery"))?;
    let wakes = context
        .extension::<Arc<dyn WakeDispatcher>>()
        .ok_or_else(|| missing("the shared mailbox wake dispatcher"))?;
    let terminals = context
        .extension::<RunTerminals>()
        .ok_or_else(|| missing("the shared run terminal owner"))?;
    let mcp = context
        .extension::<NativeRuntime>()
        .ok_or_else(|| missing("the serving MCP runtime"))?;
    let tools = mcp
        .tools()
        .ok_or_else(|| missing("the serving MCP tools"))?;
    let cancel = mcp
        .cancel()
        .ok_or_else(|| missing("the serving MCP cancellation registry"))?;
    let cutoff = pool
        .read_snapshot(async |tx| {
            let row = tx.query_one("SELECT clock_timestamp()", &[]).await?;
            let cutoff: DateTime<Utc> = row.try_get(0).map_err(RowError::from)?;
            Ok::<_, TransactionError>(cutoff)
        })
        .await
        .map_err(|_| {
            pipeline_start_failure("native pipeline recovery could not read the database clock")
        })?;
    let base_url = daemon_url_at(&runtime_bootstrap_path(&parts.home)).map_err(|_| {
        pipeline_start_failure("native pipeline webhooks require a valid daemon URL")
    })?;
    let tool_entry = CallEntry::new(Arc::clone(tools), Arc::clone(cancel), Arc::new(NoUpstream))
        .with_metrics_pool(Arc::clone(&pool));
    let owners = sweep_owners(
        Some(lanes.worker_ops.as_ref().clone()),
        context.extension::<SpawnOccupancy>(),
    )
    .map(Arc::new);
    let terminal_spawn_held: TerminalSpawnHold = Arc::new(move |terminal| {
        let owners = owners.clone();
        Box::pin(async move {
            !held_terminals(owners.as_deref(), std::slice::from_ref(&terminal))
                .await
                .is_empty()
        })
    });
    let environment: Vec<_> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let machine = lanes.hub;
    let control_slot = context
        .extension::<RunControlSlot>()
        .ok_or_else(|| missing("the MCP run control slot"))?;
    let runtime = PipelineRuntime::native(
        &context,
        NativeRuntimePorts {
            recovery_cutoff: cutoff,
            attention: Arc::clone(&lanes.attention),
            system_session_id: system_session_id(machine),
            mailbox: Arc::new(Mailbox::new(Arc::clone(&pool), Arc::clone(wakes.as_ref()))),
            renderer: StepRenderer::new(Some(Arc::new(Templates::new()))),
            command_environment: environment,
            run_services: PipelineRunServices {
                definitions: Arc::new(MailboxFacts(Arc::clone(&pool))),
                terminal: Arc::new(move |run, terminal| {
                    Box::new(terminals.terminal(run, terminal))
                }),
                delivery: Arc::clone(delivery.as_ref()),
                sessions: gobby_sessions::status_sink(&context),
                machine_id: machine,
                terminal_spawn_held,
            },
            tool_entry: Arc::new(tool_entry),
            tool_compat: tools.proxy().map(|proxy| proxy.shared_client()),
            generation: context.extension(),
            settings: Some(settings(parts.config.clone())),
            events: Some(Arc::new(PipelineEventHost::new(lanes.broker.clone()))),
            webhooks: Some(WebhookSettings {
                base_url,
                resolver: Arc::new(DnsResolver),
            }),
        },
    )
    .ok_or_else(|| pipeline_start_failure("native pipeline recovery could not be registered"))?;
    if !control_slot.bind(&runtime.control) {
        return Err(pipeline_start_failure(
            "native pipeline run control already bound",
        ));
    }
    parts
        .extensions
        .insert(PipelineExecutions::new(pool, Arc::clone(&runtime.control)));
    parts.extensions.insert(runtime);
    Ok(())
}

fn settings(config: watch::Receiver<ConfigEpoch>) -> ConfigSource {
    Arc::new(move || {
        let epoch = config.borrow();
        let mut settings = PipelineConfig::default();
        if let Some(depth) = epoch
            .active_values
            .get("pipelines.nesting_depth_limit")
            .and_then(serde_json::Value::as_u64)
            .filter(|depth| (1..=100).contains(depth))
        {
            settings.nesting_depth_limit = depth as u32;
        }
        settings.prompt_step = serde_json::Value::Object(epoch.section("pipelines.prompt_step"));
        settings
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn settings_read_dotted_pipeline_values_from_the_current_epoch() {
        let (publisher, config) = watch::channel(ConfigEpoch::unpublished());
        let read_settings = settings(config);
        publisher.send_replace(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([
                ("pipelines.nesting_depth_limit".to_owned(), json!(23)),
                (
                    "pipelines.prompt_step.profile".to_owned(),
                    json!("feature_high"),
                ),
            ])),
        });

        let actual = read_settings();
        assert_eq!(actual.nesting_depth_limit, 23);
        assert_eq!(actual.prompt_step, json!({"profile": "feature_high"}));
    }
}
