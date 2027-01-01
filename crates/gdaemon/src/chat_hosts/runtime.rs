//! Compose the daemon's shared native web-chat runtime.

use std::io;
use std::sync::Arc;

use gobby_ai::AiState;
use gobby_chat::hosts::ChatHosts;
use gobby_chat::lifecycle::LifecyclePort;
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_chat::ws_observe::ObserveHost;
use gobby_core::bootstrap::read_files_home_view_at;
use gobby_core::family::{ContextParts, Extensions, FamilyContext};
use gobby_core::machine::read_machine_id_from_home;
use gobby_projects::attachments::namespace::AttachmentNamespace;
use gobby_terminals::ws::TerminalHandle;
use gobby_voice::attached::AttachedSpeech;
use gobby_voice::engine::SpeechRuntime;
use gobby_voice::stt::SttEngine;
use gobby_voice::ws::VoiceWsHostPort;
use gobby_voice::ws_models::VoiceModelRuntime;
use uuid::Uuid;

use super::config::ConfigPorts;
use super::observe::{NativeObserve, NativeObserveTerminal};
use super::session_create::NativeSessionCreate;
use super::stored::StoredPorts;
use crate::comms_activation::OperatorIoInputs;
use crate::comms_activation::chat_sessions::TelegramReplySpeech;
use crate::comms_activation::telegram_speech::NativeTelegramReplySpeech;
use crate::front_door::sessions::{current_chat_policy, native_read_mount};
use crate::hold_open_interactions::ConversationLookup;
use crate::hold_open_interactions::answers::{StartSlot, StoredDecisions, StoredReconnect};
use crate::session_terminals::SessionTerminals;
use crate::voice_speech::WebChatSpeech;
use crate::voice_ws_host::NativeVoiceWsHost;
use crate::wake_host::NativeAttentionHost;
use crate::websocket::broker::BroadcastBroker;

/// The Sessions read mount prepared by chat startup for its later activation.
pub struct ChatSessionReads(pub axum::Router);

struct BuiltChat {
    runtime: Arc<ChatRuntime>,
    start: StartSlot,
    reads: ChatSessionReads,
    create: NativeSessionCreate,
    voice: Option<VoiceWsHostPort>,
}

// Matches the Voice payload ceiling on the existing WebSocket. The transport
// still enforces its own bound on the complete frame before claim dispatch.
const MAX_VOICE_MESSAGE_BYTES: usize = 5 * 1024 * 1024;

/// Resolve the native chat ports from the prepared daemon services.
fn build(ctx: &FamilyContext, extensions: &Extensions) -> io::Result<BuiltChat> {
    let lifecycle = extensions
        .get::<Arc<dyn LifecyclePort>>()
        .ok_or_else(|| io::Error::other("native chat needs the hook lifecycle port"))?;
    let pool = ctx
        .serve_pool()
        .ok_or_else(|| io::Error::other("native chat needs the serve pool"))?;
    let machine = read_machine_id_from_home(ctx.home())
        .ok()
        .and_then(|machine| Uuid::parse_str(&machine).ok())
        .ok_or_else(|| io::Error::other("native chat needs the daemon machine identity"))?;
    let broker = extensions
        .get::<BroadcastBroker>()
        .ok_or_else(|| io::Error::other("native chat needs the WebSocket broker"))?;
    let config = ctx.subscribe_config();
    let policy = current_chat_policy(config.clone());
    let status = gobby_sessions::status_sink(ctx);
    let ai = extensions
        .get::<Arc<AiState>>()
        .map(|ai| Arc::clone(ai.as_ref()));
    let ports = extensions
        .get::<crate::mcp::StatusPorts>()
        .map_or((0, 0), |ports| (ports.http, ports.websocket));
    let files_home =
        read_files_home_view_at(&gobby_core::bootstrap::runtime_bootstrap_path(ctx.home()))
            .ok()
            .and_then(|view| view.files_home);
    let namespace = extensions
        .get::<AttachmentNamespace>()
        .map_or_else(AttachmentNamespace::default, |namespace| *namespace);
    let stored = StoredPorts::new(
        pool.clone(),
        machine,
        config.clone(),
        status.clone(),
        ai,
        ports,
    )
    .with_attachment_cleanup(files_home, namespace);
    let hosts = Arc::new(ChatHosts::new(Arc::new(stored)));
    let wake = extensions.get::<NativeAttentionHost>();
    let handles = wake
        .as_deref()
        .and_then(NativeAttentionHost::terminal_handles);
    let settings = Arc::new(ConfigPorts::new(
        pool.clone(),
        machine,
        hosts.clone(),
        handles.map(|handles| handles.route.clone()),
        status.clone(),
        handles.map(|handles| handles.ledger.clone()),
    ));
    let start = StartSlot::default();
    let mut terminals = SessionTerminals::for_home(pool.clone(), ctx.home());
    if let Some(handle) = extensions.get::<TerminalHandle>() {
        terminals = terminals.announcing(handle, ctx.publisher());
    }
    let observe: Arc<dyn ObserveHost> = Arc::new(NativeObserve::new(
        pool.clone(),
        machine,
        policy.clone(),
        ctx.home().to_owned(),
        Arc::new(NativeObserveTerminal {
            pool: pool.clone(),
            terminals,
        }),
        broker.as_ref().clone(),
    ));
    let mut runtime = ChatRuntime::with_config_host(settings)
        .with_lifecycle(Arc::clone(lifecycle.as_ref()))
        .with_turn_host(hosts.clone())
        .with_turn_storage(pool.clone(), Some(status))
        .with_decision_host(Arc::new(StoredDecisions::new(hosts.clone(), start.clone())))
        .with_reconnect_host(Arc::new(StoredReconnect::new(hosts, start.clone())))
        .with_observe_host(observe.clone());
    let models = match (
        extensions.get::<AttachedSpeech>(),
        extensions.get::<SpeechRuntime>(),
    ) {
        (Some(attached), Some(speech)) => {
            let stt = extensions
                .get::<Arc<dyn SttEngine>>()
                .map(|engine| Arc::clone(engine.as_ref()));
            let models = Arc::new(VoiceModelRuntime::new(config.clone(), stt, move |epoch| {
                speech.engine(epoch)
            }));
            runtime = runtime.with_speech(Arc::new(WebChatSpeech::new(attached, models.clone())));
            Some(models)
        }
        _ => None,
    };
    let runtime = Arc::new(runtime);
    let voice = models.map(|models| {
        VoiceWsHostPort(Arc::new(NativeVoiceWsHost::new(
            runtime.clone(),
            Some(observe),
            models,
            broker.as_ref().clone(),
            config.clone(),
            MAX_VOICE_MESSAGE_BYTES,
        )))
    });
    Ok(BuiltChat {
        reads: ChatSessionReads(native_read_mount(&pool, machine, runtime.clone(), config)),
        create: NativeSessionCreate::new(pool, machine, policy),
        runtime,
        start,
        voice,
    })
}

pub(crate) fn publish(ctx: &FamilyContext, parts: &mut ContextParts) -> io::Result<()> {
    let BuiltChat {
        runtime,
        start,
        reads,
        create,
        voice,
    } = build(ctx, &parts.extensions)?;
    let lookup: Arc<dyn ConversationLookup> = runtime.clone();
    parts.extensions.insert(lookup);
    parts.extensions.insert(start);
    parts.extensions.insert(reads);
    parts.extensions.insert(create);
    if let Some(voice) = voice {
        parts.extensions.insert(voice);
    }
    let telegram_reply_speech = parts.extensions.get::<SpeechRuntime>().and_then(|speech| {
        let cwd = std::env::current_dir().ok()?;
        let provider = NativeTelegramReplySpeech::new(ctx.subscribe_config(), speech, &cwd);
        Some(Arc::new(provider) as Arc<dyn TelegramReplySpeech>)
    });
    parts.extensions.insert(OperatorIoInputs {
        chat_backend: Some(runtime.clone()),
        telegram_reply_speech,
        ..Default::default()
    });
    parts.extensions.insert_shared(runtime);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_chat_builder_requires_the_hook_lifecycle_port() {
        let Err(error) = build(&FamilyContext::unconfigured(), &Extensions::default()) else {
            panic!("native chat builder must refuse a missing hook lifecycle port");
        };
        assert_eq!(
            error.to_string(),
            "native chat needs the hook lifecycle port"
        );
    }
}
