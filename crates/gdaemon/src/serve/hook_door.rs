//! Serve's hook door: composes `hook_extensions` once the configuration watch exists, binds
//! the adapter port from the final context, and drains the allow audit after the doors close.
//! Dormant: the hooks family resolves Proxy until activation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::host::SharedAttentionHost;
use gobby_agents::messaging::WakeDispatcher;
use gobby_agents::messaging::wake::{LiveWakeDispatcher, WAKE_PROMPT, WakeRequest};
use gobby_agents::turn::DatabaseTurnReducer;
use gobby_chat::lifecycle::LifecyclePort;
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_comms::telegram_questions::TelegramQuestionController;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::comms_mirror_read::CommsMirrorRead;
use gobby_core::domain_error::DomainError;
use gobby_core::family::{ContextParts, Extensions, FamilyContext};
use gobby_core::recovery_step::{RecoveryRegistry, RecoverySlot, StepTiming};
use gobby_core::route_family::BoxFut;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::processor::Processor;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_sessions::{StatusWorker, status_sink, status_sink_from};
use gobby_terminals::write_api::Route;
use gobby_terminals::ws::TerminalHandle;
use gobby_voice::attached::AttachedSpeech;
use tokio::runtime::Handle;

use crate::admin_lifecycle::ports::AdminLifecyclePorts;
use crate::agent_tools::coordination_wait::{DeliveryWorker, NATIVE_CUT, WaitsOwner};
use crate::front_door::hook_execution::lanes::{DoorLifecycle, Interactions, LaneHandles};
use crate::front_door::hook_execution::registered_processor;
use crate::front_door::hook_runtime::gateway_slot;
use crate::front_door::hook_runtime::hook_extensions::{
    HookDoor, HookExtensionInputs, hook_extensions_with_backend,
};
use crate::front_door::hook_runtime::observer_host::ObserverHost;
use crate::front_door::sessions::TranscriptProcessorSlot;
use crate::hold_open_interactions::ConversationLookup;
use crate::hold_open_interactions::startup::{self, StartedInteractions, WebChatStart};
use crate::hook_handlers::composer::provider_recovery::RecoveryJobs;
use crate::hook_handoff_delivery::ProductionHandoff;
use crate::hook_inbox_drain::HubInboxDrain;
use crate::lifecycle::ownership::{ProcessorOwner, pending_interaction_cut};
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::dispatch::PreDispatch;
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::native_seat_repair::SystemProbe;
use crate::run_terminal::GtermRunHost;
use crate::wake_host::replay::{self, Dispatch, WakeReplay};
use crate::wake_host::{
    ComposerFeed, FencedWebChatWake, NativeAttentionHost, SeatForeground, SlotRoute,
    TerminalHandles, TranscriptTurn, focus_observer,
};
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

#[cfg(test)]
#[cfg(unix)]
mod composer_ledger_tests;

const TARGET: &str = "gobby.hooks";
// The worker still has direct ingest callers. The cut is exercised only in isolated fixtures.
const NATIVE_PROCESSOR_CUT: bool = false;
// Preserve the bounded shutdown of held interactions independently of the allow audit.
const HOLD_DRAIN_BOUND: Duration = Duration::from_secs(5);

/// The composed door and the hub inbox drain its recovery step bound, kept by serve for the
/// daemon's lifetime.
pub(super) struct ServedDoor {
    /// None once [`shutdown`] or the drop has taken it.
    door: Option<HookDoor>,
    drain: Option<Arc<HubInboxDrain>>,
    processor: Option<Arc<Processor>>,
    handoff_owner: Option<Arc<crate::hook_handoff_delivery::Owner>>,
    replay: Option<Arc<WakeReplay>>,
    holds: Option<Arc<WebChatStart>>,
    waits: Option<DeliveryWorker>,
    /// Rebuilt by the drop for its one spawned shutdown.
    dropped: bool,
}

/// A door that never reached [`shutdown`] still shuts down, on the current runtime if there is
/// one. A runtime that is itself stopping drops that shutdown unrun, and `dropped` keeps the
/// door inside it from spawning another.
impl Drop for ServedDoor {
    fn drop(&mut self) {
        if self.dropped {
            return;
        }
        let door = self.door.take();
        let replay = self.replay.take();
        if door.is_none()
            && replay.is_none()
            && self.processor.is_none()
            && self.handoff_owner.is_none()
            && self.waits.is_none()
        {
            return;
        }
        let drain = self.drain.take();
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(shutdown(Some(ServedDoor {
                door,
                drain,
                processor: self.processor.take(),
                handoff_owner: self.handoff_owner.take(),
                replay,
                holds: self.holds.take(),
                waits: self.waits.take(),
                dropped: true,
            })));
        }
    }
}

/// Carries the composed door from family start to serve, which takes it once. After the take
/// the context holds no path back to the door's execution.
struct HookDoorHandoff(Mutex<Option<ServedDoor>>);

/// Composes the hook door into `parts`, read through `ctx`, the context built from them.
/// Without the hub pool, a UUID machine id, the user's home, the transcript host or the native
/// tools slot the door stays unbound. A requested processor also refuses worker startup.
pub(super) async fn install(
    ctx: &FamilyContext,
    parts: &mut ContextParts,
    native_chat: bool,
) -> std::io::Result<()> {
    install_with_processor(ctx, parts, NATIVE_PROCESSOR_CUT, NATIVE_CUT, native_chat).await
}

async fn install_with_processor(
    ctx: &FamilyContext,
    parts: &mut ContextParts,
    requested: bool,
    waits: bool,
    native_chat: bool,
) -> std::io::Result<()> {
    let backend = if parts
        .extensions
        .get::<gateway_slot::GatewaySlot>()
        .is_some()
    {
        RouteBackend::Native
    } else {
        RouteBackend::Proxy
    };
    let native = processor_requested(parts, backend, requested);
    let Some(inputs) = inputs(ctx, parts) else {
        if native {
            parts.extensions.insert(ProcessorOwner::Unavailable(
                "native processor requires complete hook door inputs",
            ));
        }
        if waits {
            parts.extensions.insert(WaitsOwner::Unavailable(
                "coordination waits require complete hook door inputs",
            ));
        }
        if native_chat {
            return Err(std::io::Error::other(
                "native chat needs the hook lifecycle port",
            ));
        }
        return Ok(());
    };
    let hub = inputs.hub;
    let mut handles = lane_handles(ctx, parts, &inputs);
    let mut composer_feed = None;
    let mut replay = None;
    // Replay and the focus observer exist before the chat runtime, which is bound below.
    let web_chat = Arc::new(FencedWebChatWake::new(Arc::clone(&inputs.pool), hub));
    parts.extensions.insert_shared(Arc::clone(&web_chat));
    let wake_host = Arc::new_cyclic(|host| {
        let terminal = handles.as_ref().and_then(|handles| {
            let web_chat = Arc::clone(&web_chat);
            terminal_handles(ctx, handles, host.clone(), web_chat, &mut composer_feed)
        });
        let sink = match bind_wake_replay(
            ctx,
            parts,
            &inputs,
            host.clone(),
            handles.as_mut(),
            Arc::clone(&web_chat),
            native_chat,
        ) {
            Some((coordinator, worker)) => {
                replay = Some(coordinator);
                status_sink_from(ctx.publisher(), Some(worker), ctx.extension())
            }
            None => status_sink(ctx),
        };
        NativeAttentionHost::new(Arc::clone(&inputs.pool), inputs.hub, terminal, sink)
    });
    let door = hook_extensions_with_backend(inputs, &mut parts.extensions, backend).await;
    parts.extensions.insert_shared(Arc::clone(&wake_host));
    parts.extensions.insert(SharedAttentionHost(wake_host));
    if let Some(feed) = composer_feed {
        parts.extensions.insert(feed);
    }
    let mut lane_drain = None;
    let mut served = bind_drain_consumers(ctx, parts, door, |_, _, drain| {
        lane_drain = drain;
    });
    served.replay = replay;
    if let Some(door) = &served.door {
        lifecycle_feeds(ctx, parts, door);
    }
    if native_chat {
        crate::chat_hosts::runtime::publish(ctx, parts)?;
        if let Some(runtime) = parts.extensions.get::<ChatRuntime>() {
            web_chat.bind(&runtime);
        }
    }
    let hold_open_interactions = interactions(ctx, parts).await;
    served.holds = parts.extensions.get::<WebChatStart>();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let has_lane_handles = handles.is_some();
    if let Some(handles) = handles {
        parts
            .extensions
            .insert_shared(Arc::clone(&handles.attention));
        parts.extensions.insert(LaneHandles {
            drain: lane_drain,
            hold_open_interactions,
            ..handles
        });
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        crate::codex_window_code::install::install(&mut parts.extensions);
    }
    publish_waits(&mut served, parts, hub, waits);
    publish_door(served, parts, native).await;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if has_lane_handles {
        crate::unhealthy_ports::install(&mut parts.extensions);
        crate::run_cleanup::install(&mut parts.extensions, hub);
    }
    Ok(())
}

/// Starts the generation's coordination wait delivery before publishing its owner.
fn publish_waits(
    served: &mut ServedDoor,
    parts: &mut ContextParts,
    hub: uuid::Uuid,
    requested: bool,
) {
    if !requested {
        return;
    }
    let owner = match start_waits(parts, hub) {
        Ok(worker) => {
            served.waits = Some(worker);
            WaitsOwner::Native
        }
        Err(reason) => WaitsOwner::Unavailable(reason),
    };
    parts.extensions.insert(owner);
}

fn start_waits(parts: &ContextParts, hub: uuid::Uuid) -> Result<DeliveryWorker, &'static str> {
    let pool = parts
        .serve_pool
        .as_ref()
        .ok_or("coordination waits require a serve pool")?;
    if !pool.capture_fence().is_armed_for(pool) {
        return Err("coordination waits require an armed serve pool");
    }
    let dispatcher = parts
        .extensions
        .get::<Arc<dyn WakeDispatcher>>()
        .ok_or("coordination waits require a wake dispatcher")?;
    DeliveryWorker::start(Arc::clone(pool), hub, Arc::clone(&*dispatcher)).map_err(|error| {
        tracing::error!(target: TARGET, ?error, "coordination wait delivery did not start");
        "coordination wait delivery did not start"
    })
}

async fn publish_door(mut served: ServedDoor, parts: &mut ContextParts, native: bool) {
    if native && let Err(reason) = install_processor(&mut served, parts).await {
        parts.extensions.insert(ProcessorOwner::Unavailable(reason));
        shutdown(Some(served)).await;
        return;
    }
    parts
        .extensions
        .insert(HookDoorHandoff(Mutex::new(Some(served))));
}

fn bind_wake_replay(
    ctx: &FamilyContext,
    parts: &mut ContextParts,
    inputs: &HookExtensionInputs,
    host: Weak<NativeAttentionHost>,
    handles: Option<&mut LaneHandles>,
    web_chat: Arc<FencedWebChatWake>,
    native_chat: bool,
) -> Option<(Arc<WakeReplay>, Arc<StatusWorker>)> {
    if !replay::owner_cut(ctx) {
        return None;
    }
    let registry = parts.extensions.get::<RecoveryRegistry>()?;
    let dispatcher = handles
        .as_ref()
        .map(|handles| Arc::clone(&handles.wake))
        .unwrap_or_default();
    let dispatch: Arc<Dispatch> = Arc::new(move |session| -> BoxFut<'static, _> {
        let host = host.clone();
        let dispatcher = Arc::clone(&dispatcher);
        let web_chat = Arc::clone(&web_chat);
        Box::pin(async move {
            let host = host.upgrade().ok_or_else(|| {
                DomainError::internal(std::io::Error::other("attention host has stopped"))
            })?;
            dispatcher
                .dispatch(
                    host.as_ref(),
                    &*web_chat,
                    WakeRequest {
                        session,
                        prompt: WAKE_PROMPT,
                        require_unread: true,
                        bypass_debounce: false,
                        expected_terminal: None,
                    },
                )
                .await
        })
    });
    let replay = WakeReplay::new(Arc::clone(&inputs.pool), inputs.hub, dispatch);
    let replay = if let Some(processor) = parts.extensions.get::<TranscriptProcessorSlot>() {
        replay.with_transcript_refresh(
            move |session| processor.refresh_for_wake(session),
            ctx.config_publisher(),
        )
    } else {
        replay
    };
    let replay = if native_chat {
        replay.with_web_chat_recheck(ctx.config_publisher())
    } else {
        replay
    };
    let replay = Arc::new(replay);
    if let Err(error) = replay.register(&registry) {
        tracing::warn!(target: TARGET, ?error, "native wake replay registration refused");
        return None;
    }
    let downstream = ctx
        .extension::<StatusWorker>()
        .unwrap_or_else(|| Arc::new(StatusWorker(Arc::new(|_, _| {}))));
    let worker = replay.subscribe(downstream);
    if let Some(handles) = handles {
        handles.status = Arc::clone(&worker);
    }
    parts.extensions.insert_shared(Arc::clone(&worker));
    parts.extensions.insert_shared(Arc::clone(&replay));
    let wakes: Arc<dyn WakeDispatcher> = replay.clone();
    parts.extensions.insert(wakes);
    Some((replay, worker))
}

fn bind_drain_consumers(
    ctx: &FamilyContext,
    parts: &mut ContextParts,
    door: HookDoor,
    publish_lane: impl FnOnce(&mut ContextParts, &HookDoor, Option<Arc<HubInboxDrain>>),
) -> ServedDoor {
    let drain = recovery_steps(ctx, parts, &door);
    if let Some(drain) = &drain {
        match parts.extensions.get::<RecoveryRegistry>() {
            Some(registry) => {
                match drain.register_shared(&registry) {
                    Ok(()) => parts.extensions.insert_shared(drain.clone()),
                    Err(error) => {
                        tracing::warn!(target: TARGET, ?error, "native inbox recovery registration refused")
                    }
                }
                let pool = parts
                    .extensions
                    .get::<crate::native_pools::ActiveLeasePool>()
                    .unwrap_or_default();
                if let Err(error) = HubInboxDrain::register_classification(&registry, pool) {
                    tracing::warn!(target: TARGET, ?error, "native hook barrier classification registration refused");
                }
            }
            None => tracing::warn!(target: TARGET, "native inbox recovery has no registry"),
        }
    }
    publish_lane(parts, &door, drain.clone());
    ServedDoor {
        door: Some(door),
        drain,
        processor: None,
        handoff_owner: None,
        replay: None,
        holds: None,
        waits: None,
        dropped: false,
    }
}

/// The composition's inputs from serve's handles, or None when one is missing.
fn inputs(ctx: &FamilyContext, parts: &ContextParts) -> Option<HookExtensionInputs> {
    let pool = present(ctx.serve_pool(), DOOR_UNBOUND, "serve pool");
    let transcripts = present(
        ctx.extension::<TranscriptHost>(),
        DOOR_UNBOUND,
        "TranscriptHost",
    );
    let tools = present(
        ctx.extension::<NativeToolsSlot>(),
        DOOR_UNBOUND,
        "NativeToolsSlot",
    );
    let (Some(pool), Some(transcripts), Some(tools)) = (pool, transcripts, tools) else {
        return None;
    };
    let hub = gobby_core::machine::read_machine_id_from_home(&parts.home)
        .ok()
        .and_then(|id| id.parse().ok());
    let (Some(hub), Some(user_home)) = (hub, std::env::home_dir()) else {
        tracing::warn!(target: TARGET, "the hook door needs a UUID machine id and a user home; it stays unbound");
        return None;
    };
    // The unconfigured default; each pass reads a configured archive from the epoch.
    let archive_dir = transcripts.archive_root(None);
    Some(HookExtensionInputs {
        pool,
        hub,
        home: parts.home.clone(),
        user_home: Some(user_home.clone()),
        environment: std::env::vars_os().collect(),
        observer: ObserverHost {
            user_home,
            archive_dir,
            transcript_permits: std::sync::Arc::clone(transcripts.permits()),
            config: parts.config.clone(),
            // One cache for the daemon: serve composes the door once.
            native_failures: Default::default(),
        },
        tools: NativeToolsSlot::clone(&tools),
        coordinator: Arc::new(SessionCoordinator::default()),
    })
}

/// The lanes' shared handles from values already in hand: no I/O and no await. The daemon's
/// one wake dispatcher and recovery owner are built here; the session coordinator is the one
/// the hook extensions' activation shares. None when serve
/// published no worker operations, activity pulse, transcript host, native tools slot, status
/// worker, broadcast broker or lifecycle ports, which only Rust mode has; each missing handle is
/// warned by type name.
fn lane_handles(
    ctx: &FamilyContext,
    parts: &ContextParts,
    inputs: &HookExtensionInputs,
) -> Option<LaneHandles> {
    let worker_ops = present(ctx.extension::<WorkerOps>(), LANES_UNBOUND, "WorkerOps");
    let activity = present(
        ctx.extension::<ActivityPulse>(),
        LANES_UNBOUND,
        "ActivityPulse",
    );
    let transcripts = present(
        ctx.extension::<TranscriptHost>(),
        LANES_UNBOUND,
        "TranscriptHost",
    );
    let tools = present(
        ctx.extension::<NativeToolsSlot>(),
        LANES_UNBOUND,
        "NativeToolsSlot",
    );
    let status = present(
        ctx.extension::<StatusWorker>(),
        LANES_UNBOUND,
        "StatusWorker",
    );
    let broker = present(
        ctx.extension::<BroadcastBroker>(),
        LANES_UNBOUND,
        "BroadcastBroker",
    );
    let lifecycle = present(
        ctx.extension::<AdminLifecyclePorts>(),
        LANES_UNBOUND,
        "AdminLifecyclePorts",
    );
    Some(LaneHandles {
        // None until the native communications owner is published.
        comms_mirror_read: ctx
            .extension::<Arc<dyn CommsMirrorRead>>()
            .map(|read| Arc::clone(&*read)),
        // Installed only when Voice runs natively, so None until then.
        attached_speech: ctx.extension::<AttachedSpeech>(),
        pool: Arc::clone(&inputs.pool),
        home: inputs.home.clone(),
        user_home: inputs.observer.user_home.clone(),
        hub: inputs.hub,
        config: parts.config.clone(),
        publisher: Arc::clone(&parts.publisher),
        worker_ops: worker_ops?,
        activity: activity?,
        transcripts: transcripts?,
        tools: tools?,
        status: status?,
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        stop: lifecycle?.stop.clone(),
        drain: None,
        coordinator: Arc::clone(&inputs.coordinator),
        hold_open_interactions: None,
        broker: BroadcastBroker::clone(&*broker?),
        attention: Arc::new(AttentionStore::with_frame_publisher(
            Arc::clone(&inputs.pool),
            || (Utc::now(), Instant::now()),
            Arc::clone(&parts.publisher),
        )),
    })
}

/// The local terminal services of the wake host over the lanes' dispatcher and attention, or
/// None while serve publishes no route slot.
fn terminal_handles(
    ctx: &FamilyContext,
    handles: &LaneHandles,
    host: Weak<NativeAttentionHost>,
    web_chat: Arc<FencedWebChatWake>,
    feed: &mut Option<ComposerFeed>,
) -> Option<TerminalHandles> {
    let slot = present(
        ctx.extension::<RwLock<Option<Arc<Route>>>>(),
        LANES_UNBOUND,
        "TerminalRouteSlot",
    )?;
    let observer = focus_observer(host, Arc::clone(&handles.wake), web_chat);
    let (ledger, probe) =
        if let Some(owner) = ctx.extension::<crate::wake_host::NativeComposerLedger>() {
            let ledger = Arc::clone(&owner.0);
            let probe = Arc::new(crate::wake_host::LedgerProbe(Arc::clone(&ledger)));
            (ledger, probe)
        } else {
            let (receiver, ledger, probe) =
                ComposerFeed::start(handles.home.clone(), Arc::clone(&handles.pool), handles.hub);
            *feed = Some(receiver);
            (ledger, probe)
        };
    #[cfg(unix)]
    if let Some(gate) = ctx.extension::<crate::terminal_tools::target_gate::NativeTargetGate>()
        && (!gate.attach_ledger(Arc::clone(&ledger))
            || !gate.attach_attention(Arc::clone(&handles.attention)))
    {
        tracing::error!(target: TARGET, "Composer ledger already attached");
        return None;
    }
    Some(TerminalHandles {
        route: Arc::new(SlotRoute::new(slot, observer)),
        ledger,
        probe,
        turn: Arc::new(TranscriptTurn::new(
            Arc::clone(&handles.pool),
            handles.hub,
            handles.user_home.clone(),
            handles.config.clone(),
        )),
        foreground: Arc::new(SeatForeground::new(
            Arc::clone(&handles.pool),
            Arc::new(SystemProbe),
        )),
        attention: Arc::clone(&handles.attention),
        screen: Arc::new(GtermRunHost::new(
            Arc::clone(&handles.pool),
            handles.home.clone(),
            handles.hub,
        )),
        lease: ctx.extension::<TerminalHandle>().unwrap_or_default(),
    })
}

const DOOR_UNBOUND: &str = "the hook door needs a serve handle that is missing; it stays unbound";
const LANES_UNBOUND: &str = "the hook lanes need a serve handle that is missing; they stay unbound";
const HOLDS_UNBOUND: &str =
    "the held interactions need a serve handle that is missing; every hold is refused";

/// `value`, warning with `unbound` and the handle's type name when it is missing.
fn present<T>(value: Option<T>, unbound: &str, handle: &str) -> Option<T> {
    if value.is_none() {
        tracing::warn!(target: TARGET, handle, "{unbound}");
    }
    value
}

/// The hub's recovery steps on the bound path. Unbound: no inbox drain.
fn recovery_steps(
    _ctx: &FamilyContext,
    _parts: &mut ContextParts,
    door: &HookDoor,
) -> Option<Arc<HubInboxDrain>> {
    door.shared_drain()
}

/// The lifecycle feeds the bound door serves: the web-chat lifecycle port over the door's own
/// execution, read lazily through its slot, for the hub's own machine.
fn lifecycle_feeds(ctx: &FamilyContext, parts: &mut ContextParts, door: &HookDoor) {
    let hub = gobby_core::machine::read_machine_id_from_home(&parts.home)
        .ok()
        .and_then(|id| id.parse().ok());
    let (Some(pool), Some(hub)) = (ctx.serve_pool(), hub) else {
        return;
    };
    crate::completion_delivery::native::install(ctx, &mut parts.extensions, Arc::clone(&pool), hub);
    crate::expansion_runtime::install(ctx, &mut parts.extensions, Arc::clone(&pool), hub);
    crate::wake_host::install_restart_reconciliation(&parts.extensions);
    let port: Arc<dyn LifecyclePort> =
        Arc::new(DoorLifecycle::new(door.lifecycle_execution(), pool, hub));
    parts.extensions.insert(port);
}

/// The pending interactions the bound door holds open. Unbound, or while the worker still serves
/// them: none.
async fn interactions(
    ctx: &FamilyContext,
    parts: &mut ContextParts,
) -> Option<Arc<dyn Interactions>> {
    interactions_with(ctx, parts, pending_interaction_cut(ctx)).await
}

async fn interactions_with(
    ctx: &FamilyContext,
    parts: &mut ContextParts,
    cut: bool,
) -> Option<Arc<dyn Interactions>> {
    if !cut {
        return None;
    }
    let start = web_chat_start(ctx, parts);
    if let Some(start) = &start {
        if let Some(slot) = parts
            .extensions
            .get::<crate::hold_open_interactions::answers::StartSlot>()
            && slot.set(Arc::clone(start)).is_err()
        {
            tracing::warn!(target: TARGET, "web-chat start is already bound");
            return None;
        }
        parts.extensions.insert_shared(Arc::clone(start));
    }
    Some(Arc::new(StartedInteractions(start)))
}

/// The process's one web-chat start, registered for its recovery slot. With a piece missing
/// nothing is registered: the slot fails and the lane refuses every hold.
fn web_chat_start(ctx: &FamilyContext, parts: &ContextParts) -> Option<Arc<WebChatStart>> {
    let pool = present(ctx.serve_pool(), HOLDS_UNBOUND, "serve pool")?;
    let broker = present(
        ctx.extension::<BroadcastBroker>(),
        HOLDS_UNBOUND,
        "BroadcastBroker",
    )?;
    let lookup = present(
        parts.extensions.get::<Arc<dyn ConversationLookup>>(),
        HOLDS_UNBOUND,
        "ConversationLookup",
    )?;
    let registry = present(
        parts.extensions.get::<RecoveryRegistry>(),
        HOLDS_UNBOUND,
        "RecoveryRegistry",
    )?;
    let start = WebChatStart::new(
        Arc::clone(&pool),
        Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::clone(
            &*broker,
        ))),
        Some(Arc::clone(&*lookup)),
        Arc::new(DatabaseTurnReducer::new(pool, status_sink(ctx))),
        ctx.extension::<TelegramQuestionController>(),
    );
    if let Err(error) = startup::register(&registry, Arc::clone(&start)) {
        tracing::warn!(target: TARGET, ?error, "web-chat start registration refused");
        return None;
    }
    Some(start)
}

/// The gateway's pre-dispatch policy for the front door's routes: this door's when hooks are
/// Native, otherwise the preflight as given.
pub fn gateway(
    routes: &BTreeMap<String, RouteBackend>,
    preflight: Option<Arc<dyn PreDispatch>>,
    extensions: &mut Extensions,
) -> Option<Arc<dyn PreDispatch>> {
    gateway_slot::gateway(routes, preflight, extensions)
}

/// Takes the composed door out of the final context and binds its adapter port from it. Serve
/// keeps the door for the daemon's lifetime.
pub(super) fn bind(ctx: &FamilyContext) -> Option<ServedDoor> {
    let served = ctx.extension::<HookDoorHandoff>()?.0.lock().ok()?.take()?;
    served.door.as_ref()?.bind(ctx);
    Some(served)
}

/// Once the doors have closed: stops the coordination wait delivery while its wakes still
/// work, ends the held interactions within the allow audit's own limit, drains that audit,
/// then stops the hub's recovery. Logs counts only.
pub(super) async fn shutdown(served: Option<ServedDoor>) {
    let Some(mut served) = served else {
        return;
    };
    if let Some(waits) = served.waits.take()
        && let Err(error) = waits.shutdown().await
    {
        tracing::error!(target: TARGET, %error, "coordination wait delivery did not stop");
    }
    if let Some(replay) = served.replay.take()
        && let Err(error) = replay.close().await
    {
        tracing::error!(target: TARGET, %error, "wake replay did not stop");
    }
    let drain = served.drain.take();
    if let Some(holds) = served.holds.take() {
        let bound = served.door.as_ref().map_or(HOLD_DRAIN_BOUND, |door| {
            door.audit_timeout().min(HOLD_DRAIN_BOUND)
        });
        holds.stop(bound).await;
    }
    if let Some(door) = served.door.take() {
        if let Some(bound) = door.audit_bound {
            #[cfg(test)]
            let _ = tests::OBSERVED_AUDIT_BOUND.try_with(|seen| seen.set(Some(bound)));
            let counts = door.shutdown_audit(bound).await;
            tracing::info!(target: TARGET, ?counts, "hook door allow audit drained");
        }
        stop_recovery(drain).await;
    }
    if let Some(processor) = served.processor.take() {
        processor.stop().await;
    }
    if let Some(owner) = served.handoff_owner.take() {
        owner.stop().await;
    }
}

/// Stops the hub inbox drain after the allow audit. Unbound: nothing to stop.
async fn stop_recovery(drain: Option<Arc<HubInboxDrain>>) {
    if let Some(drain) = drain
        && let Err(error) = drain.stop_for_shutdown().await
    {
        tracing::error!(target: TARGET, ?error, "hook inbox drain did not stop");
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod processor_registration_tests;

#[cfg(all(test, unix))]
mod processor_tests;

#[cfg(all(test, unix))]
mod waits_tests;

fn processor_requested(parts: &ContextParts, backend: RouteBackend, requested: bool) -> bool {
    requested
        && backend == RouteBackend::Native
        && parts
            .config
            .borrow()
            .active_values
            .get("message_tracking.enabled")
            .and_then(serde_json::Value::as_bool)
            != Some(false)
}

/// Start the generation's shared processor before publishing its worker cut.
async fn install_processor(
    served: &mut ServedDoor,
    parts: &mut ContextParts,
) -> Result<(), &'static str> {
    let pool = parts
        .serve_pool
        .as_ref()
        .ok_or("missing processor serve pool")?;
    if !pool.capture_fence().is_armed_for(pool) || served.door.is_none() {
        return Err("native processor requires an armed hook door");
    }
    let processor = registered_processor(&mut parts.extensions, pool)?;
    #[cfg(all(test, unix))]
    let gate = parts
        .extensions
        .get::<processor_registration_tests::SnapshotGate>();
    processor
        .start_registered(pool, async {
            #[cfg(all(test, unix))]
            if let Some(gate) = gate {
                gate.hold().await;
            }
        })
        .await
        .map_err(|_| "native processor registration snapshot unavailable")?;
    served.processor = Some(Arc::clone(&processor));
    served.handoff_owner = parts.extensions.get();
    // The last step that can fail: a refusal shuts the processor down before anything binds it.
    if let Some(handoff) = parts.extensions.get::<ProductionHandoff>() {
        parts
            .extensions
            .get::<RecoveryRegistry>()
            .ok_or("native handoff recovery requires the recovery registry")?
            .register(
                "hooks",
                RecoverySlot::DeadHandoffResume,
                StepTiming::EveryStart,
                handoff,
            )
            .map_err(|_| "native handoff recovery registration refused")?;
    }
    if let Some(slot) = parts.extensions.get::<TranscriptProcessorSlot>() {
        slot.bind(&processor);
    }
    parts.extensions.insert(ProcessorOwner::Native(processor));
    Ok(())
}
