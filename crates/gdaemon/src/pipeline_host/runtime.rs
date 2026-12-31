use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_agents::completion_wait::CompletionWaiter;
use gobby_agents::messaging::Mailbox;
use gobby_ai::llm::TextGenerationService;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::recovery_step::RecoveryRegistry;
use gobby_core::webhook_transport::Resolver;
use gobby_pipelines::executions::{ExecutionStore, PipelineExecution};
use gobby_pipelines::executor::{
    ApprovalManager, BoxFuture, CommandRunner, CompletionDelivery, ConfigSource, Executor,
    PipelineEvents, PipelineLoader, PipelineSessions, ProjectContext, PromptRunner,
    PromptRunnerSource, ToolHost,
};
use gobby_pipelines::render::StepRenderer;
use gobby_pipelines::runs::{RunControl, RunHost, RunPorts};
use gobby_pipelines::store::PipelineStore;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::mcp::{cancel::CallEntry, compat_client::CompatClient};
use crate::websocket::broker::BroadcastBroker;

use super::webhooks::PreparedWebhook;
use super::{
    CompletionReads, ExecutionCompletions, NativePipelineRunHost, NativePipelineSessions,
    PipelineProjectContext, PipelinePromptRunner, PipelineRunServices, PipelineToolHost,
    PipelineWaitHost, events::PipelineEventHost, exec::PipelineCommandRunner,
};

pub struct WebhookSettings {
    pub base_url: String,
    pub resolver: Arc<dyn Resolver>,
}

pub struct RuntimePorts {
    pub machine_id: Uuid,
    pub system_session_id: Uuid,
    pub mailbox: Arc<Mailbox>,
    pub renderer: StepRenderer,
    pub commands: Arc<dyn CommandRunner>,
    pub sessions: Arc<dyn PipelineSessions>,
    pub runs: Arc<dyn RunHost>,
    pub loader: Arc<dyn PipelineLoader>,
    pub tools: Arc<dyn ToolHost>,
    pub project: Option<Arc<dyn ProjectContext>>,
    pub prompts: Option<PromptRunnerSource>,
    pub settings: Option<ConfigSource>,
    pub events: Option<Arc<dyn PipelineEvents>>,
    pub webhooks: Option<WebhookSettings>,
}

/// Daemon services shared with the dormant pipeline runtime.
pub struct NativeRuntimePorts {
    /// Database clock captured before the daemon starts admitting work.
    pub recovery_cutoff: DateTime<Utc>,
    pub attention: Arc<AttentionStore>,
    pub system_session_id: Uuid,
    pub mailbox: Arc<Mailbox>,
    pub renderer: StepRenderer,
    pub command_environment: Vec<(String, String)>,
    pub run_services: PipelineRunServices,
    pub tool_entry: Arc<CallEntry>,
    pub tool_compat: Option<Arc<CompatClient>>,
    pub generation: Option<Arc<TextGenerationService>>,
    pub settings: Option<ConfigSource>,
    pub events: Option<Arc<dyn PipelineEvents>>,
    pub webhooks: Option<WebhookSettings>,
}

/// The lease owner constructs one instance and shares its control with every entry point.
/// Construction only binds ports. It starts no tasks and mounts no routes.
pub struct PipelineRuntime {
    pub control: Arc<RunControl>,
    pub waiter: Arc<CompletionWaiter>,
}

impl PipelineRuntime {
    /// Compose against the daemon's serving pool, completion waiter, and event broker.
    pub fn native(context: &FamilyContext, ports: NativeRuntimePorts) -> Option<Self> {
        let pool = context.serve_pool()?;
        let waiter = context.extension::<CompletionWaiter>()?;
        let registry = context.extension::<RecoveryRegistry>()?;
        let events = ports.events.or_else(|| {
            let broker = context.extension::<BroadcastBroker>()?;
            Some(Arc::new(PipelineEventHost::new(broker.as_ref().clone())))
        });
        let machine = ports.run_services.machine_id;
        let sessions = NativePipelineSessions::new(
            Arc::clone(&pool),
            Arc::clone(&ports.run_services.sessions),
            machine,
        );
        let prompts = ports.generation.map(|service| {
            let runner: Arc<dyn PromptRunner> = Arc::new(PipelinePromptRunner(service));
            let source: PromptRunnerSource = Arc::new(move || Some(Arc::clone(&runner)));
            source
        });
        let tools = PipelineToolHost::native(ports.tool_entry, Arc::clone(&pool), machine);
        let tools = match ports.tool_compat {
            Some(compat) => tools.with_compat(compat),
            None => tools,
        };
        let runtime = Self::new(
            Arc::clone(&pool),
            waiter,
            RuntimePorts {
                machine_id: machine,
                system_session_id: ports.system_session_id,
                mailbox: ports.mailbox,
                renderer: ports.renderer,
                commands: Arc::new(PipelineCommandRunner::new(ports.command_environment)),
                sessions: Arc::new(sessions),
                runs: Arc::new(NativePipelineRunHost::new(
                    Arc::clone(&pool),
                    ports.run_services,
                )),
                loader: Arc::new(PipelineStore::from_shared_pool(Arc::clone(&pool))),
                tools: Arc::new(tools),
                project: Some(Arc::new(PipelineProjectContext::new(
                    Arc::clone(&pool),
                    machine,
                ))),
                prompts,
                settings: ports.settings,
                events,
                webhooks: ports.webhooks,
            },
        );
        if let Err(error) = super::recovery::register(
            &registry,
            pool,
            Arc::clone(&runtime.control),
            ports.attention,
            machine,
            ports.recovery_cutoff,
        ) {
            tracing::warn!(target: "gobby.workflows", ?error, "Could not register pipeline recovery");
            return None;
        }
        Some(runtime)
    }

    pub fn new(pool: Arc<Pool>, waiter: Arc<CompletionWaiter>, ports: RuntimePorts) -> Self {
        let delivery = Arc::new(Delivery {
            completions: ExecutionCompletions::new(
                Arc::clone(&pool),
                Arc::clone(&waiter),
                ports.mailbox,
            ),
            webhooks: ports.webhooks,
        });
        let store = || ExecutionStore::new(Arc::clone(&pool), None);
        let mut approvals = ApprovalManager::new(store()).with_delivery(delivery.clone());
        if let Some(events) = &ports.events {
            approvals = approvals.with_events(Arc::clone(events));
        }
        let reads = CompletionReads::native(Arc::clone(&pool));
        let mut executor = Executor::new(
            store(),
            ports.renderer,
            Arc::new(approvals),
            ports.commands,
            ports.system_session_id,
        )
        .with_wait_host(Arc::new(PipelineWaitHost::new(
            Arc::clone(&waiter),
            Arc::new(reads),
        )))
        .with_tool_host(ports.tools)
        .with_loader(Arc::clone(&ports.loader))
        .with_sessions(Arc::clone(&ports.sessions))
        .with_delivery(delivery.clone());
        if let Some(project) = ports.project {
            executor = executor.with_project_context(project);
        }
        if let Some(prompts) = ports.prompts {
            executor = executor.with_prompt_runners(prompts);
        }
        if let Some(settings) = ports.settings {
            executor = executor.with_config_source(settings);
        }
        if let Some(events) = ports.events {
            executor = executor.with_events(events);
        }
        let control = Arc::new(RunControl::new_bound(
            pool,
            RunPorts {
                machine_id: ports.machine_id,
                executor,
                loader: ports.loader,
                sessions: ports.sessions,
                delivery,
                host: ports.runs,
            },
        ));
        Self { control, waiter }
    }
}

struct Delivery {
    completions: ExecutionCompletions,
    webhooks: Option<WebhookSettings>,
}

impl Delivery {
    async fn webhook(&self, prepare: impl FnOnce(&WebhookSettings) -> Option<PreparedWebhook>) {
        if let Some(settings) = &self.webhooks
            && let Some(webhook) = prepare(settings)
        {
            let _ = webhook.deliver(settings.resolver.as_ref()).await;
        }
    }
}

impl CompletionDelivery for Delivery {
    fn webhook_approval_pending<'a>(
        &'a self,
        execution: &'a PipelineExecution,
        pipeline: &'a Value,
        step_id: &'a str,
        token: &'a str,
        message: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.webhook(move |settings| {
            PreparedWebhook::approval_pending(
                &settings.base_url,
                execution,
                pipeline,
                step_id,
                token,
                message,
            )
        }))
    }

    fn webhook_completed<'a>(
        &'a self,
        execution: &'a PipelineExecution,
        pipeline: &'a Value,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.webhook(move |_| PreparedWebhook::completed(execution, pipeline)))
    }

    fn webhook_failed<'a>(
        &'a self,
        execution: &'a PipelineExecution,
        pipeline: &'a Value,
        error: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.webhook(move |_| PreparedWebhook::failed(execution, pipeline, error)))
    }

    fn notify_completion<'a>(
        &'a self,
        execution_id: Uuid,
        status: &'a str,
        pipeline_name: &'a str,
        outputs: Option<&'a Map<String, Value>>,
        error: Option<&'a str>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.completions.notify_completion(
            execution_id,
            status,
            pipeline_name,
            outputs,
            error,
        ))
    }
}
