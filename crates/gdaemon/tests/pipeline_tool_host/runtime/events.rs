use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::capture::{CapturedOutput, Held, RunTerminal, StopOutcome, TerminalIncarnation};
use gobby_agents::completion_wait::CompletionWaiter;
use gobby_agents::effects::EffectFailure;
use gobby_agents::messaging::Mailbox;
use gobby_agents::messaging::admission::{DefinitionFacts, DefinitionSource};
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::domain_error::DomainError;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::recovery_step::RecoveryRegistry;
use gobby_core::route_family::BoxFut;
use gobby_daemon::pipeline_host::{NativeRuntimePorts, PipelineRunServices, PipelineRuntime};
use gobby_daemon::websocket::broker::{Batch, BroadcastBroker, ConnectionId};
use gobby_daemon::websocket::subscriptions::EntryMode;
use gobby_pipelines::executor::ExecError;
use gobby_pipelines::render::StepRenderer;
use gobby_pipelines::store::{CreateDefinition, DefinitionSource as PipelineSource, PipelineStore};
use gobby_workflows::templates::Templates;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use super::{Dispatcher, FIRST, Fixture, Gateway, MACHINE, PROJECT, SERVER, Wake, call};

struct UnusedAgentPorts;

impl DefinitionSource for UnusedAgentPorts {
    fn enabled<'a>(
        &'a self,
        _role: &'a str,
        _project_id: Uuid,
    ) -> BoxFut<'a, Result<Option<DefinitionFacts>, DomainError>> {
        panic!("the synthetic pipeline must not resolve an agent definition")
    }
}

impl CompletionDelivery for UnusedAgentPorts {
    fn deliver_completion(
        &self,
        _handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        panic!("the synthetic pipeline must not end an agent run")
    }
}

impl RunTerminal for UnusedAgentPorts {
    fn present<'a>(
        &'a self,
        _bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        panic!("the synthetic pipeline must not inspect a terminal")
    }

    fn capture<'a>(
        &'a self,
        _bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        panic!("the synthetic pipeline must not capture a terminal")
    }

    fn stop<'a>(
        &'a self,
        _bound: Option<&'a TerminalIncarnation>,
        _deadline: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        panic!("the synthetic pipeline must not stop a terminal")
    }
}

#[test]
fn native_pipeline_run_delivers_events_to_the_shared_broker() {
    let Some(fx) = Fixture::new() else { return };
    fx.run(async {
        let name = "fixture-native-pipeline-events";
        PipelineStore::from_shared_pool(Arc::clone(&fx.pool))
            .create(CreateDefinition {
                project_id: Some(PROJECT),
                name: name.into(),
                description: None,
                enabled: true,
                version: "1.0.0".into(),
                definition_json: json!({"name": name, "type": "pipeline", "steps": [{
                    "id": "gate",
                    "mcp": {"server": SERVER, "tool": "echo"},
                    "approval": {"required": true},
                }]}),
                canvas_json: None,
                source: PipelineSource::Custom,
                tags: None,
            })
            .await
            .expect("register synthetic pipeline through the definition store");

        let broker = BroadcastBroker::default();
        let mut extensions = Extensions::new();
        extensions.insert(broker.clone());
        extensions.insert(CompletionWaiter::default());
        extensions.insert(RecoveryRegistry::default());
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let home = tempfile::tempdir().expect("isolated family home");
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&fx.pool)),
            config,
            home: home.path().to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let (tool_entry, _) = Gateway::entry();
        let runtime = PipelineRuntime::native(
            &context,
            NativeRuntimePorts {
                recovery_cutoff: Utc::now(),
                attention: Arc::new(AttentionStore::new(
                    Arc::clone(&fx.pool),
                    || (Utc::now(), Instant::now()),
                    |_| Box::pin(async {}),
                )),
                system_session_id: FIRST,
                mailbox: Arc::new(Mailbox::new(
                    Arc::clone(&fx.pool),
                    Dispatcher::new(Wake::Delivered),
                )),
                renderer: StepRenderer::new(Some(Arc::new(Templates::new()))).with_env(Vec::new()),
                command_environment: Vec::new(),
                run_services: PipelineRunServices {
                    definitions: Arc::new(UnusedAgentPorts),
                    terminal: Arc::new(|_, _| Box::new(UnusedAgentPorts)),
                    delivery: Arc::new(UnusedAgentPorts),
                    sessions: Arc::new(|_| {}),
                    machine_id: MACHINE,
                    terminal_spawn_held: Arc::new(|_| Box::pin(async { false })),
                },
                tool_entry,
                tool_compat: None,
                generation: None,
                settings: None,
                events: None,
                webhooks: None,
            },
        )
        .expect("compose dormant native pipeline runtime");
        let (send, mut receive) = mpsc::unbounded_channel::<Message>();
        let sink = futures_util::sink::unfold(send, |send, frame| async move {
            send.send(frame)
                .map_err(|_| std::io::Error::other("fixture receiver closed"))?;
            Ok::<_, std::io::Error>(send)
        });
        let socket = broker
            .register(
                ConnectionId::new(1),
                EntryMode::Browser,
                false,
                Box::pin(sink),
                || {},
            )
            .expect("register pipeline test subscriber");
        broker.add_subscriptions(socket.id(), vec!["pipeline_event".into()]);

        let settled = runtime
            .control
            .run_foreground(call(name))
            .await
            .expect("start pipeline");
        let Err(ExecError::ApprovalRequired(approval)) = settled else {
            panic!("pipeline must reach its synthetic approval gate");
        };
        let marker = "fixture publication boundary";
        broker.reply(
            &socket,
            Batch::text(marker.into()).expect("small fixture marker"),
        );
        let mut events = Vec::new();
        loop {
            let Some(Message::Text(frame)) =
                tokio::time::timeout(Duration::from_secs(3), receive.recv())
                    .await
                    .expect("broker reaches publication boundary")
            else {
                panic!("expected pipeline text frames");
            };
            if frame.as_str() == marker {
                break;
            }
            events
                .push(serde_json::from_str::<Value>(frame.as_str()).expect("pipeline frame JSON"));
        }
        let names: Vec<_> = events
            .iter()
            .map(|frame| frame["event"].as_str().expect("event name"))
            .collect();
        assert_eq!(names.first(), Some(&"pipeline_started"));
        assert_eq!(names.last(), Some(&"approval_required"));
        for event in &events {
            assert_eq!(event["type"], "pipeline_event");
            assert_eq!(event["execution_id"], json!(approval.execution_id));
        }
        assert!(
            events
                .last()
                .and_then(|event| event["token"].as_str())
                .is_some_and(|token| token == approval.token)
        );
    });
}
