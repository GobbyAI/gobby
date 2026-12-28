//! A rule's inline call that takes its time: the session slot its hook holds meanwhile, and the
//! blocking budget of the hook that waits behind it.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::hook_ledger::Ledger;
use gobby_daemon::front_door::hook_execution::lanes::{HookBroadcast, LaneOverrides, WebhookPorts};
use gobby_daemon::front_door::hook_runtime::hook_extensions::{
    HookDoor, HookExtensionInputs, hook_extensions,
};
use gobby_daemon::front_door::hook_runtime::observer_host::ObserverHost;
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_ingress::{Door, Replay, ReplayOutcome, encodes_denial};
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::{HookEvent, HookResponse};
use tokio::sync::Notify;

use super::*;
use crate::hook_execution::lane_handles;
use crate::hooks_ingress::{
    Home, PEER, delivery, door_over, observe, session_post, unkeyed_resolver,
};
use crate::hooks_policy::{WAIT, context_with_lanes};

/// A tool whose first call signals `entered` and then waits for `release`.
#[derive(Clone, Default)]
struct HeldTool(Arc<Held>);

#[derive(Default)]
struct Held {
    calls: AtomicUsize,
    entered: Notify,
    release: Notify,
}

impl ToolFamily for HeldTool {
    fn server(&self) -> ToolServer {
        let held = Arc::clone(&self.0);
        let tool = ToolDefinition::from_input_schema(
            NATIVE_TOOL,
            "Synthetic held tool",
            json!({"type": "object", "properties": {}}),
            move |_: ToolContext, _: Value| {
                let held = Arc::clone(&held);
                async move {
                    if held.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        held.entered.notify_one();
                        held.release.notified().await;
                    }
                    Ok(json!({"fixture": "held result"}))
                }
            },
        );
        ToolServer::new(MCP_SERVER, "Synthetic held tool", vec![tool])
    }
}

/// A slot that serves `held`. It holds the tools weakly, so the caller keeps them.
fn held_tools(held: &HeldTool) -> Result<(NativeToolsSlot, Arc<NativeTools>)> {
    let registry = ToolRegistry::new(vec![Box::new(held.clone())])?;
    let table = BackendTable::new(
        [(ToolKey::new(MCP_SERVER, NATIVE_TOOL), Backend::Native)],
        Some(Arc::new(ClosedGateway)),
    )?;
    let tools = Arc::new(NativeTools::new(registry, table, Arc::new(NoCallers)));
    let slot = NativeToolsSlot::default();
    slot.fill(&tools);
    Ok((slot, tools))
}

/// The context production's `hook_extensions` composes over `hub` for the gobby home `home`, with
/// its port bound.
async fn composed(
    hub: &Hub,
    home: &Path,
    tools: NativeToolsSlot,
) -> Result<(HookDoor, Arc<FamilyContext>)> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = ContextExtensions::new();
    extensions.insert(hub.transcripts.clone());
    let inputs = HookExtensionInputs {
        pool: Arc::clone(&hub.pool),
        hub: uuid(HUB)?,
        home: hub.home.clone(),
        user_home: Some(hub.home.clone()),
        environment: Vec::new(),
        observer: ObserverHost {
            user_home: hub.home.clone(),
            archive_dir: hub.home.join("fixture-transcript-archive"),
            transcript_permits: Arc::clone(hub.transcripts.permits()),
            config: config.clone(),
            native_failures: Default::default(),
        },
        tools,
        coordinator: std::sync::Arc::new(
            gobby_ingress::sessions::coordinator::SessionCoordinator::default(),
        ),
    };
    let owner = hook_extensions(inputs, &mut extensions).await;
    extensions.insert(lane_handles(
        &hub.pool,
        &hub.transcripts,
        &hub.home,
        uuid(HUB)?,
    ));
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(super::super::Frames::default()),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&hub.pool)),
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    owner.bind(&context);
    Ok((owner, Arc::new(context)))
}

/// The drain's replay of `body` through the door and the port `context` holds, waiting `timeout`
/// for the session's slot.
async fn replayed(
    context: &FamilyContext,
    home: &Home,
    envelope_id: &str,
    body: &Value,
    timeout: Duration,
) -> Result<ReplayOutcome> {
    let door = context
        .extension::<Door>()
        .ok_or_else(|| anyhow!("the composition inserts the door"))?;
    let port = context
        .extension::<AdapterExecutionPort>()
        .ok_or_else(|| anyhow!("the composition inserts the port"))?;
    let execution = Arc::clone(&port.0);
    let replay = Replay {
        ledger: &Ledger::new(home.path.join("hooks/inbox")),
        envelope_id,
        envelope: body,
        hub: uuid(HUB)?,
        session: Some(uuid(SESSION)?),
        timeout,
    };
    Ok(door
        .replay(replay, move |admitted| {
            Box::pin(async move { execution.execute(admitted).await })
        })
        .await)
}

/// The session's own CLI posts `body` to the HTTP door over `context`. Fails unless the hook is
/// answered without a denial.
async fn posted(
    context: &Arc<FamilyContext>,
    home: &Home,
    envelope_id: &str,
    body: &Value,
) -> Result<()> {
    let door = door_over(&home.path, unkeyed_resolver(), Arc::clone(context));
    let request = session_post(envelope_id, body, SESSION);
    let answer = observe(door.handle(request, PEER.parse()?, false).await).await;
    let allowed = answer["body"]
        .as_object()
        .is_some_and(|body| !encodes_denial(body));
    if answer["status"] != 200 || !allowed {
        return Err(anyhow!("the live hook was refused: {answer}"));
    }
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

/// An inline call runs inside the session slot its own hook was granted: it asks for no slot of
/// its own, so the hook ends before its deadline. The slot is the one `hook_extensions` inserts,
/// and another hook of the session cannot have it meanwhile.
#[test]
fn an_inline_call_runs_inside_its_hooks_granted_slot() -> Result<()> {
    let hub = claude_hub()?;
    calling_rule(&hub, NATIVE_TOOL, json!({}), true)?;
    let held = HeldTool::default();
    let (slot, _tools) = held_tools(&held)?;
    let home = Home::new(Some(HUB));
    let body = delivery("claude", "pre-tool-use", tool("Read", &hub));

    let (first, second) = runtime()?.block_on(async {
        let (_owner, context) = composed(&hub, &home.path, slot).await?;
        let holding = posted(&context, &home, "n-1767225600000-holding", &body);
        let behind = async {
            held.0.entered.notified().await;
            let wait = Duration::from_millis(200);
            let outcome = replayed(&context, &home, "n-1767225600000-behind", &body, wait).await;
            held.0.release.notify_one();
            outcome
        };
        let both = async { tokio::join!(holding, behind) };
        anyhow::Ok(tokio::time::timeout(WAIT * 2, both).await?)
    })?;

    first?;
    assert_eq!(second?, ReplayOutcome::AdapterTimeout, "the slot is held");
    assert_eq!(held.0.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

/// A replayed hook vouches for no session, so its rules run and their inline calls do not. The
/// same hook live makes its call. Python calls for both (recorded difference): a hook spooled
/// while the daemon was down loses its rules' calls.
#[test]
fn a_replayed_hook_makes_no_inline_call() -> Result<()> {
    let hub = claude_hub()?;
    calling_rule(&hub, NATIVE_TOOL, json!({}), false)?;
    let held = HeldTool::default();
    held.0.release.notify_one();
    let (slot, _tools) = held_tools(&held)?;
    let home = Home::new(Some(HUB));
    let body = delivery("claude", "pre-tool-use", tool("Read", &hub));
    let calls = || held.0.calls.load(Ordering::SeqCst);

    let runtime = runtime()?;
    let (_owner, context) = runtime.block_on(composed(&hub, &home.path, slot))?;
    let replay = replayed(&context, &home, "n-1767225600000-replayed", &body, WAIT);
    assert_eq!(runtime.block_on(replay)?, ReplayOutcome::Settled);
    assert_eq!(calls(), 0, "a replayed hook calls nothing");
    let ran = session_variables(&hub)?;
    assert_eq!(ran.get(RAN), Some(&json!(true)), "its rule ran");

    runtime.block_on(posted(&context, &home, "n-1767225600000-live", &body))?;
    assert_eq!(calls(), 1, "the same hook live calls once");
    Ok(())
}

/// A webhook lane that records the deadline each blocking call is given.
#[derive(Clone, Default)]
struct Deadlines(Arc<Mutex<Vec<Instant>>>);

impl Webhooks for Deadlines {
    fn blocking<'a>(
        &'a self,
        _event: &'a HookEvent,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        if let Ok(mut seen) = self.0.lock() {
            seen.push(deadline);
        }
        Box::pin(async { Ok(None) })
    }

    fn dispatch<'a>(
        &'a self,
        _event: &'a HookEvent,
        _response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

impl HookBroadcast for Deadlines {
    fn broadcast<'a>(
        &'a self,
        _scope: &'a EpochScope,
        _admission: Option<(&'a BoundSession, &'a SessionRow)>,
        _event: &'a HookEvent,
        _exported: &'a HookResponse,
    ) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

impl LaneOverrides for Deadlines {
    fn webhooks(&self) -> Option<WebhookPorts> {
        Some(WebhookPorts {
            broadcast: Arc::new(self.clone()),
            webhooks: Arc::new(self.clone()),
        })
    }
}

/// How long the second hook waits behind the first.
const BEHIND: Duration = Duration::from_secs(2);

/// Waiting for the session's turn spends none of a hook's blocking budget of 20 seconds
/// (hooks.py:306-313). The native driver gives the wait back to the budget that the webhooks
/// read, through every driver that wraps it; one that drops the budget loses the wait.
#[test]
fn a_wait_for_the_sessions_turn_spends_no_webhook_time() -> Result<()> {
    let hub = claude_hub()?;
    calling_rule(&hub, NATIVE_TOOL, json!({}), true)?;
    let held = HeldTool::default();
    let (inline_tools, _tools) = held_tools(&held)?;
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            inline_tools,
            ..seams(&hub)
        },
    );
    let deadlines = Deadlines::default();
    let lanes: Arc<dyn LaneOverrides> = Arc::new(deadlines.clone());
    let port = adapter_execution(context_with_lanes(
        &hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
        config_channel(ConfigEpoch::unpublished()),
        Some(lanes),
    )?);

    let released = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(async {
            let first = port.0.execute(before_tool(&hub).admitted());
            let second = async {
                held.0.entered.notified().await;
                let release = async {
                    tokio::time::sleep(BEHIND).await;
                    let released = Instant::now();
                    held.0.release.notify_one();
                    released
                };
                tokio::join!(port.0.execute(before_tool(&hub).admitted()), release)
            };
            let both = async { tokio::join!(first, second) };
            let (first, (second, released)) = tokio::time::timeout(WAIT * 2, both).await?;
            for outcome in [first, second] {
                outcome.map_err(|error| anyhow!("door refused: {error:?}"))?;
            }
            anyhow::Ok(released)
        })?;

    let seen = deadlines.0.lock();
    let seen = seen
        .map_err(|_| anyhow!("the deadline log is poisoned"))?
        .clone();
    let [_, waited] = seen.as_slice() else {
        return Err(anyhow!("two blocking calls, got {}", seen.len()));
    };
    let left = waited.saturating_duration_since(released);
    // A wait charged to the hook leaves at most 18 seconds: the budget of 20 less `BEHIND`.
    // The rest of the margin is for a busy machine.
    assert!(
        left > Duration::from_secs(18),
        "{left:?} left after the wait"
    );
    Ok(())
}
