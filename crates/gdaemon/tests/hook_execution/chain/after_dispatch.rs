//! What the door does once a pass has been dispatched, or could not be: which claims settle, which
//! staged effects a receipt carries, how a failed dispatch answers, and the shared app-server
//! worker no registration ties to a session.

use gobby_core::hook_ledger::HookMachineMismatch;
use gobby_daemon::front_door::hook_execution::lanes::{HookBroadcast, WebhookPorts};
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEventType};

use super::super::{ENVELOPE, Receipts, Reply, decided, prepared, staged, staging, with_receipts};
use super::*;

/// A live start without a verdict is sent again, so it pins nobody and mints nothing; the same
/// start without a live decision does both.
#[test]
fn r2_a_live_hook_without_a_verdict_pins_nobody() -> Result<()> {
    let hub = marked_hub()?;
    ensure_capability_signing_key(&hub.home)?;
    let door = binding(&hub, Parts::with(&Recorder::new(allow)));

    let undecided = answered(&door, &owners_start(&hub).live(RUN))?;
    assert!(!undecided.evaluated);
    assert_eq!(undecided.credential, None);
    assert_eq!(pinned(&hub)?, None, "no verdict, no pin");

    let settled = answered(&door, &owners_start(&hub))?;
    assert!(settled.credential.is_some());
    assert_eq!(pinned(&hub)?, Some(i32::try_from(OWNER_PID)?));
    Ok(())
}

/// A proven claim whose hook ran its rules for no session has no verdict, so its live decision
/// mints nothing. The retry that names the session mints.
#[test]
fn r2_a_live_decision_bound_to_no_session_mints_nothing() -> Result<()> {
    let hub = owned_hub("active")?;
    ensure_capability_signing_key(&hub.home)?;
    let door = binding(&hub, Parts::with(&Recorder::new(allow)));
    let call = || call_from(&hub, Some(hook_of(Some(OWNER_PID)))).live(RUN);

    let unbound = answered(&door, &call().header(SUCCESSOR))?;
    assert!(!unbound.evaluated);
    assert_eq!(unbound.credential, None);

    assert!(answered(&door, &call())?.credential.is_some(), "the retry");
    Ok(())
}

/// A replayed hook's refusal leaves its envelope for the next pass. Only the machine mismatch
/// says that the envelope is not this hub's.
#[test]
fn c4_only_a_machine_mismatch_replays_as_one() -> Result<()> {
    for (code, expected) in [
        ("claimant_unverified", ReplayOutcome::Failed),
        (HookMachineMismatch::CODE, ReplayOutcome::MachineMismatch),
    ] {
        let home = Home::new(Some(HUB));
        let body = delivery("claude", "pre-tool-use", hub_tool_call("/srv/app"));
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(Door::default().replay(
                Replay {
                    ledger: &Ledger::new(home.path.join("hooks/inbox")),
                    envelope_id: "n-1767225600000-refused",
                    envelope: &body,
                    hub: uuid(HUB)?,
                    session: Some(uuid(SESSION)?),
                    timeout: Duration::from_secs(10),
                },
                move |_| Box::pin(async move { Err(AdapterExecutionError::Forbidden { code }) }),
            ));
        assert_eq!(outcome, expected, "{code}");
    }
    Ok(())
}

/// A rule pass that answers `reply`. With `lose_checkouts` the worktree handler that runs after it
/// can no longer read the hub's checkouts.
struct BeforeWorktree {
    url: String,
    lose_checkouts: bool,
    reply: Reply,
}

impl RuleDriver for BeforeWorktree {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        let loses = self.lose_checkouts && input.event.event_type == HookEventType::WorktreeRemove;
        // The sync client blocks, so it runs on a thread that holds no runtime.
        let renamed = !loses
            || std::thread::scope(|scope| {
                let rename = scope.spawn(|| -> Result<()> {
                    connect_readwrite_without_grant(&self.url)?.batch_execute(
                        "ALTER TABLE project_checkouts RENAME TO fixture_lost_checkouts",
                    )?;
                    Ok(())
                });
                rename.join().is_ok_and(|renamed| renamed.is_ok())
            });
        let reply = if renamed {
            (self.reply)()
        } else {
            Err(DriverError::InputUnavailable)
        };
        Box::pin(async move { reply })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// A handler that fails after the rules staged effects takes them with it: the hook continues and
/// its receipt carries none. The control's handler succeeds, so its receipt carries them.
#[test]
fn a_failed_handlers_receipt_carries_no_staged_effects() -> Result<()> {
    for (lose_checkouts, expected) in [(false, staged()), (true, StagedEffects::default())] {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        let receipts = Receipts::new(prepared);
        let pass = Arc::new(BeforeWorktree {
            url: hub.database.url().to_owned(),
            lose_checkouts,
            reply: staging,
        });
        let parts = Parts {
            receipts: Some(receipts.clone()),
            ..Parts::with(&pass)
        };
        let input = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "WorktreeRemove",
            "worktree_path": format!("{}/fixture-worktree", hub.project_dir),
        });
        let delivery = Delivery::claude("worktree-remove", EpochScope::Local, input)
            .header(SESSION)
            .envelope(ENVELOPE);

        let outcome = answered(&binding(&hub, parts), &delivery)?;

        assert!(!encodes_denial(&outcome.response), "{:?}", outcome.response);
        let carried: Vec<_> = receipts
            .seen()
            .into_iter()
            .map(|request| request.staged_effects)
            .collect();
        assert_eq!(
            carried,
            [serde_json::to_value(expected)?],
            "checkouts lost: {lose_checkouts}"
        );
    }
    Ok(())
}

const WEBHOOK_REASON: &str = "a webhook said no";

type WebhookReply = fn() -> Result<Option<HookResponse>, DispatchError>;

/// A webhook lane that records the events it may block and answers each with `reply`, beside a
/// feed that records what it is sent and a compaction lane whose second read finds a fresh boundary.
#[derive(Clone)]
struct Watched {
    blocking: Arc<Mutex<Vec<HookEventType>>>,
    frames: Arc<Mutex<Vec<(HookEventType, HookResponse)>>>,
    reply: WebhookReply,
}

impl Watched {
    fn new(reply: WebhookReply) -> Self {
        Self {
            blocking: Arc::default(),
            frames: Arc::default(),
            reply,
        }
    }

    fn blocking(&self) -> Result<Vec<HookEventType>> {
        let seen = self.blocking.lock();
        Ok(seen
            .map_err(|_| anyhow!("the event log is poisoned"))?
            .clone())
    }

    /// Every hook the feed was sent, with the response it shows.
    fn frames(&self) -> Result<Vec<(HookEventType, HookResponse)>> {
        let sent = self.frames.lock();
        Ok(sent.map_err(|_| anyhow!("the feed is poisoned"))?.clone())
    }
}

impl Webhooks for Watched {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        _deadline: std::time::Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        if let Ok(mut seen) = self.blocking.lock() {
            seen.push(event.event_type);
        }
        let reply = (self.reply)();
        Box::pin(async move { reply })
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

impl HookBroadcast for Watched {
    fn broadcast<'a>(
        &'a self,
        _scope: &'a EpochScope,
        _admission: Option<(&'a BoundSession, &'a SessionRow)>,
        event: &'a HookEvent,
        exported: &'a HookResponse,
    ) -> BoxFut<'a, ()> {
        if let Ok(mut frames) = self.frames.lock() {
            frames.push((event.event_type, exported.clone()));
        }
        Box::pin(async {})
    }
}

impl CompactionReader for Watched {
    fn scan<'a>(
        &'a self,
        _event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        let fresh = matches!(query, BoundaryQuery::After(_));
        let newest = if fresh { "boundary-2" } else { "boundary-1" };
        Box::pin(async move {
            Ok(Some(BoundaryScan {
                newest: Some(newest.to_owned()),
                fresh,
            }))
        })
    }
}

impl CompactionPart for Watched {
    fn delivery<'a>(
        &'a self,
        bound: Option<&'a BoundSession>,
        scope: HookMutationScope,
        shutting_down: bool,
        now: DateTime<Utc>,
    ) -> Box<dyn CompactionDelivery + 'a> {
        Box::new(NoOwners {
            bound,
            scope,
            shutting_down,
            now,
        })
    }

    fn transcript(&self) -> Arc<dyn CompactionReader> {
        Arc::new(self.clone())
    }
}

impl LaneOverrides for Watched {
    fn compaction(&self) -> Option<Arc<dyn CompactionPart>> {
        Some(Arc::new(self.clone()))
    }

    fn webhooks(&self) -> Option<WebhookPorts> {
        Some(WebhookPorts {
            broadcast: Arc::new(self.clone()),
            webhooks: Arc::new(self.clone()),
        })
    }
}

/// A rule pass that stages effects on a compaction and on nothing else.
struct StagesOnCompact(bool);

impl RuleDriver for StagesOnCompact {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        let stages = self.0 && input.event.event_type == HookEventType::PreCompact;
        let reply = if stages { staging() } else { allow() };
        Box::pin(async move { reply })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// A held compaction that the next hook replays has no receipt of its own. When its rules stage
/// effects it is refused before its webhooks, and the live hook's receipt carries none of them.
/// The control stages nothing, so its replay goes on to its webhooks.
#[test]
fn h1_a_replays_staged_effects_never_reach_the_live_receipt() -> Result<()> {
    use HookEventType::{BeforeTool, PreCompact};
    for (stages, expected) in [
        (true, vec![BeforeTool]),
        (false, vec![PreCompact, BeforeTool]),
    ] {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        let watched = Watched::new(|| Ok(None));
        let receipts = Receipts::new(prepared);
        let parts = Parts {
            lanes: Some(Arc::new(watched.clone())),
            receipts: Some(receipts.clone()),
            ..Parts::with(&Arc::new(StagesOnCompact(stages)))
        };
        let door = binding(&hub, parts);
        let transcript = json!(format!("{}/transcript.jsonl", hub.project_dir));
        let compact = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "PreCompact",
            "trigger": "auto",
            "transcript_path": transcript,
        });
        let mut call = hub_tool_call(&hub.project_dir);
        call["transcript_path"] = transcript;

        for (hook_type, input) in [("pre-compact", compact), ("pre-tool-use", call)] {
            let delivery = Delivery::claude(hook_type, EpochScope::Local, input)
                .header(SESSION)
                .envelope(ENVELOPE);
            answered(&door, &delivery)?;
        }

        assert_eq!(watched.blocking()?, expected, "stages: {stages}");
        let carried: Vec<_> = receipts
            .seen()
            .into_iter()
            .map(|request| request.staged_effects)
            .collect();
        assert_eq!(
            carried,
            [serde_json::to_value(StagedEffects::default())?],
            "stages: {stages}"
        );
    }
    Ok(())
}

/// The door over a pass that stages effects, with `reply` as every webhook's answer.
fn webhook_door(hub: &Hub, receipts: &Arc<Receipts>, reply: WebhookReply) -> HookExecution {
    let parts = Parts {
        lanes: Some(Arc::new(Watched::new(reply))),
        ..with_receipts(&Recorder::new(staging), receipts)
    };
    binding(hub, parts)
}

fn webhook_block() -> Result<Option<HookResponse>, DispatchError> {
    Ok(Some(HookResponse {
        decision: HookDecision::Deny,
        reason: Some(WEBHOOK_REASON.to_owned()),
        ..HookResponse::default()
    }))
}

/// A webhook's block answers the hook, and the receipt still carries what the rules staged.
#[test]
fn a_webhook_block_keeps_the_rules_staged_effects() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let receipts = Receipts::new(prepared);
    let door = webhook_door(&hub, &receipts, webhook_block);
    let call = hub_tool_call(&hub.project_dir);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, call)
        .header(SESSION)
        .envelope(ENVELOPE);

    let outcome = answered(&door, &delivery)?;

    assert!(denied(&outcome.response), "{:?}", outcome.response);
    let [request] = receipts
        .seen()
        .try_into()
        .map_err(|seen| anyhow!("{seen:?}"))?;
    assert_eq!(request.staged_effects, serde_json::to_value(staged())?);
    Ok(())
}

/// A dispatch that fails blocks a tool call without a verdict and refuses any other hook. Neither
/// prepares a receipt, so what the rules staged is recorded nowhere.
#[test]
fn a_failed_dispatch_blocks_a_tool_and_carries_nothing() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let receipts = Receipts::new(prepared);
    let door = webhook_door(&hub, &receipts, || Err(DispatchError::SeamUnavailable));
    let sent = |hook_type, input| {
        Delivery::claude(hook_type, EpochScope::Local, input)
            .header(SESSION)
            .envelope(ENVELOPE)
    };

    let call = sent("pre-tool-use", hub_tool_call(&hub.project_dir));
    let outcome = answered(&door, &call)?;
    assert!(denied(&outcome.response), "{:?}", outcome.response);
    assert!(!outcome.evaluated, "a failed dispatch is no verdict");

    let started = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SubagentStart",
        "agent_id": "agent-1",
        "agent_type": "general-purpose",
    });
    let refused = run(&door, &sent("subagent-start", started))?;
    assert!(
        matches!(refused, Err(AdapterExecutionError::Unavailable { .. })),
        "{refused:?}"
    );
    assert_eq!(receipts.seen(), [], "no receipt is prepared");
    Ok(())
}

/// A header that names no row here binds no session, whatever conversation the body names: the
/// rules run for none, so there is no verdict and no receipt for what they staged.
#[test]
fn a_hook_bound_to_no_session_prepares_no_receipt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let receipts = Receipts::new(prepared);
    let pass = Recorder::new(staging);
    let call = hub_tool_call(&hub.project_dir);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, call)
        .header(SUCCESSOR)
        .envelope(ENVELOPE);

    let outcome = answered(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?;

    let seen = pass.seen().ok_or_else(|| anyhow!("the rule pass runs"))?;
    assert_eq!(seen.session_id, None);
    assert!(!outcome.evaluated);
    assert_eq!(receipts.seen(), []);
    Ok(())
}

/// Links `SESSION` to the running agent run `RUN`, whose resume metadata is `resume`.
fn owning_run(hub: &Hub, resume: &Value) -> Result<()> {
    hub.session(SUCCESSOR, SUCCESSOR_EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status, resume_metadata_json)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid, 'claude',
                 'Fixture run', 'running', $5::text::jsonb)",
        &[&RUN, &HUB, &SUCCESSOR, &SESSION, &resume.to_string()],
    )?;
    admin.execute(
        "UPDATE sessions SET agent_run_id = $1::text::uuid WHERE id = $2::text::uuid",
        &[&RUN, &SESSION],
    )?;
    Ok(())
}

/// A run whose resume is not finished yet cannot end its session. The hook is answered as one to
/// send again, and no rule runs.
#[test]
fn an_unfinished_resume_asks_for_the_hook_again() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    owning_run(
        &hub,
        &json!({"daemon_stop_resume_phase": "launch_requested"}),
    )?;
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionEnd",
        "reason": "other",
        "terminal_context": {"gobby_agent_run_id": RUN},
    });
    let end = Delivery::claude("session-end", EpochScope::Local, input)
        .header(SESSION)
        .agent_run();
    let pass = Recorder::new(allow);

    let refused = run(&binding(&hub, Parts::with(&pass)), &end)?;

    assert_eq!(
        refused,
        Err(AdapterExecutionError::AgentRunIdentityPending {
            reason: "provisional resume is missing its original run identity".to_owned(),
        })
    );
    assert_eq!(pass.seen(), None, "no rule pass runs");
    Ok(())
}

/// A hook process whose parent is a shared app-server worker.
fn shared_worker() -> Option<VerifiedSocketPeer> {
    let start = ProcessStart::from_unix_micros(CLI_START * 1_000_000);
    let claimant = PeerClaimant::SharedHost {
        parent_pid: OWNER_PID,
        start,
    };
    Some(VerifiedSocketPeer::new(HOOK_PID, start, Some(claimant)))
}

/// A shared worker's hook is refused whenever it names a session, because no registration ties
/// the worker to it. Python lets one without an API key through (recorded difference). An
/// unverified run header proves nothing.
#[test]
fn r1_a_shared_worker_speaks_for_no_session() -> Result<()> {
    let hub = owned_hub("active")?;
    let keyless = |mut delivery: Delivery| {
        delivery.key_machine = None;
        delivery
    };
    let call = || call_from(&hub, shared_worker());
    let start = || owners_start(&hub).peer(shared_worker());
    let mut unnamed = call();
    unnamed.input["session_id"] = json!("");

    for delivery in [
        call(),
        keyless(call()),
        start(),
        keyless(start()),
        call().agent_run(),
        keyless(unnamed),
    ] {
        refused_twice(&hub, &delivery, "claimant_unverified")?;
    }
    Ok(())
}

/// A verified run is owned by its run, so its hooks pass from a shared worker too.
#[test]
fn r1_a_verified_runs_hook_passes_from_a_shared_worker() -> Result<()> {
    let hub = owned_hub("active")?;
    owning_run(&hub, &json!({}))?;
    let pass = Recorder::new(allow);
    let mut delivery = call_from(&hub, shared_worker()).agent_run();
    delivery.agent = Some(AgentClaims {
        agent_run_id: Some(RUN.to_owned()),
        ..claims(SESSION, HUB)
    });

    answered(&binding(&hub, Parts::with(&pass)), &delivery)?;

    let seen = pass.seen().ok_or_else(|| anyhow!("the rule pass runs"))?;
    assert_eq!(seen.session_id, Some(uuid(SESSION)?));
    Ok(())
}

/// A rule pass that answers `reply` after it has changed the event with `shape`. It stands in for
/// what an adapter puts on an event that cannot arrive through this door.
struct Shaping {
    shape: fn(&mut HookEvent),
    reply: Reply,
}

impl RuleDriver for Shaping {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        (self.shape)(input.event);
        let reply = (self.reply)();
        Box::pin(async move { reply })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// Leaves the event as the adapter built it.
fn unshaped(_event: &mut HookEvent) {}

/// A Codex wrapper whose command is no literal, from a hook that is no native `PreToolUse`.
fn as_wrapper(event: &mut HookEvent) {
    event.metadata.remove("_native_shell_cwd_unproven");
    event
        .data
        .insert("tool_name".into(), json!("functions.exec"));
    event.data.insert(
        "tool_input".into(),
        json!("await tools.exec_command({cmd: input})"),
    );
    event
        .metadata
        .insert("_native_hook_type".into(), json!("pre_tool_use"));
}

/// The reason one Codex shell call that names no workdir is denied with, when the rule pass shapes
/// it with `shape` and every webhook answers `reply`.
fn codex_denial(shape: fn(&mut HookEvent), reply: WebhookReply) -> Result<Option<String>> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let built: Built = Arc::default();
    let parts = Parts {
        codex: Some(codex_port(&built)),
        lanes: Some(Arc::new(Watched::new(reply))),
        ..Parts::with(&Arc::new(Shaping {
            shape,
            reply: allow,
        }))
    };
    let call = codex_bash(&hub.project_dir, HUB, "touch notes.txt");
    let delivery = Delivery::claude("PreToolUse", EpochScope::Local, call)
        .source("codex")
        .header(SESSION);
    let response = answered(&binding(&hub, parts), &delivery)?.response;
    assert!(denied(&response), "{response:?}");
    Ok(reason(&response).map(str::to_owned))
}

/// A webhook's block answers a call whose working directory is unproven, before the door's own
/// refusal of it (hook_manager.py:630-644, then _tool.py:64-85).
#[test]
fn a_webhook_block_outranks_the_unproven_directory_refusal() -> Result<()> {
    let refused = format!("{T1_HEAD}{T1_RETRY_HUB}");
    assert_eq!(codex_denial(unshaped, || Ok(None))?, Some(refused));
    assert_eq!(
        codex_denial(unshaped, webhook_block)?.as_deref(),
        Some(WEBHOOK_REASON)
    );
    Ok(())
}

/// A webhook's block answers a Codex wrapper with no literal command, before the door's own refusal
/// of it (hook_manager.py:630-644, then _tool.py:100-110).
#[test]
fn a_webhook_block_outranks_the_wrapper_refusal() -> Result<()> {
    let refused = "functions.exec shell wrapper command must be one statically attributable \
                   literal exec_command call";
    assert_eq!(
        codex_denial(as_wrapper, || Ok(None))?.as_deref(),
        Some(refused)
    );
    assert_eq!(
        codex_denial(as_wrapper, webhook_block)?.as_deref(),
        Some(WEBHOOK_REASON)
    );
    Ok(())
}

/// The door's refusal keeps what the rules left behind: the context they added, and the effects
/// they staged for the receipt.
#[test]
fn a_door_refusal_keeps_the_rules_context_and_staged_effects() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let built: Built = Arc::default();
    let watched = Watched::new(|| Ok(None));
    let receipts = Receipts::new(prepared);
    let pass = Recorder::new(|| {
        Ok(DriverOutcome {
            staged_effects: staged(),
            ..decided(HookResponse {
                context: Some("synthetic context".to_owned()),
                ..HookResponse::default()
            })
        })
    });
    let parts = Parts {
        codex: Some(codex_port(&built)),
        lanes: Some(Arc::new(watched.clone())),
        ..with_receipts(&pass, &receipts)
    };
    let call = codex_bash(&hub.project_dir, HUB, "touch notes.txt");
    let delivery = Delivery::claude("PreToolUse", EpochScope::Local, call)
        .source("codex")
        .header(SESSION)
        .envelope(ENVELOPE);

    let response = answered(&binding(&hub, parts), &delivery)?.response;

    let refused = format!("{T1_HEAD}{T1_RETRY_HUB}");
    assert_eq!(reason(&response), Some(refused.as_str()), "{response:?}");
    let [(_, shown)] = watched
        .frames()?
        .try_into()
        .map_err(|frames| anyhow!("{frames:?}"))?;
    assert!(
        shown
            .context
            .as_deref()
            .is_some_and(|context| context.contains("synthetic context")),
        "{shown:?}"
    );
    let [request] = receipts
        .seen()
        .try_into()
        .map_err(|seen| anyhow!("{seen:?}"))?;
    assert_eq!(request.staged_effects, serde_json::to_value(staged())?);
    Ok(())
}

/// What the feed is sent for one Claude tool call, with `pass` as its rules and `reply` as every
/// webhook's answer, and what the CLI is answered.
type Fed = (Vec<(HookEventType, HookResponse)>, Map<String, Value>);

/// See [`Fed`].
fn fed<D: RuleDriver + 'static>(pass: &Arc<D>, reply: WebhookReply) -> Result<Fed> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let watched = Watched::new(reply);
    let parts = Parts {
        lanes: Some(Arc::new(watched.clone())),
        ..Parts::with(pass)
    };
    let call = hub_tool_call(&hub.project_dir);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, call).header(SESSION);
    let response = answered(&binding(&hub, parts), &delivery)?.response;
    Ok((watched.frames()?, response))
}

/// A hook whose dispatch failed never ran to its end, so the feed shows nothing of it. A failed
/// rule pass is an ordinary block, which the feed shows (rule_evaluator.py:184-201).
#[test]
fn the_feed_shows_a_failed_rule_pass_and_no_failed_dispatch() -> Result<()> {
    let (frames, response) = fed(&Recorder::new(allow), || {
        Err(DispatchError::SeamUnavailable)
    })?;
    assert!(denied(&response), "{response:?}");
    assert!(frames.is_empty(), "{frames:?}");

    let failed = Recorder::new(|| Err(DriverError::DefinitionsUnavailable));
    let (frames, response) = fed(&failed, || Ok(None))?;
    assert!(denied(&response), "{response:?}");
    let [(event, shown)] = frames.try_into().map_err(|frames| anyhow!("{frames:?}"))?;
    assert_eq!(
        (event, shown.decision),
        (HookEventType::BeforeTool, HookDecision::Block)
    );
    Ok(())
}

/// The command of a validated apply is for the CLI alone: it gets the rewrite, and the feed shows
/// the hook without it (hook_manager.py:737-750). Any other rewrite is shown.
#[test]
fn the_feed_omits_a_validated_applys_rewrite() -> Result<()> {
    fn validated(event: &mut HookEvent) {
        event.data.insert(
            "_validated_apply_command".into(),
            json!("synthetic rewrite marker"),
        );
    }
    let rewrite = || Map::from_iter([("command".to_owned(), json!("rewritten"))]);
    for (shape, expected) in [
        (unshaped as fn(&mut HookEvent), Some(rewrite())),
        (validated, None),
    ] {
        let pass = Arc::new(Shaping {
            shape,
            reply: || {
                Ok(decided(HookResponse {
                    modified_input: Some(Map::from_iter([(
                        "command".to_owned(),
                        json!("rewritten"),
                    )])),
                    ..HookResponse::default()
                }))
            },
        });

        let (frames, response) = fed(&pass, || Ok(None))?;

        assert_eq!(
            response["hookSpecificOutput"]["updatedInput"],
            Value::Object(rewrite()),
            "the CLI keeps its rewrite"
        );
        let [(_, shown)] = frames.try_into().map_err(|frames| anyhow!("{frames:?}"))?;
        assert_eq!(shown.modified_input, expected);
    }
    Ok(())
}

/// A held compaction that the next hook replays is not that hook. When the live hook's handler
/// fails, the feed shows nothing, though the replay ahead of it ran to its end.
#[test]
fn a_replay_ahead_of_a_failed_hook_is_not_its_completion() -> Result<()> {
    for (lose_checkouts, expected) in [(false, vec![HookEventType::WorktreeRemove]), (true, vec![])]
    {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        let watched = Watched::new(|| Ok(None));
        let parts = Parts {
            lanes: Some(Arc::new(watched.clone())),
            ..Parts::with(&Arc::new(BeforeWorktree {
                url: hub.database.url().to_owned(),
                lose_checkouts,
                reply: allow,
            }))
        };
        let door = binding(&hub, parts);
        let transcript = format!("{}/transcript.jsonl", hub.project_dir);
        let compact = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "PreCompact",
            "trigger": "auto",
            "transcript_path": transcript,
        });
        let removal = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "WorktreeRemove",
            "worktree_path": format!("{}/fixture-worktree", hub.project_dir),
            "transcript_path": transcript,
        });

        for (hook_type, input) in [("pre-compact", compact), ("worktree-remove", removal)] {
            let delivery = Delivery::claude(hook_type, EpochScope::Local, input).header(SESSION);
            answered(&door, &delivery)?;
        }

        assert_eq!(
            watched.blocking()?,
            [HookEventType::PreCompact, HookEventType::WorktreeRemove],
            "the held compaction ran first"
        );
        let shown: Vec<_> = watched
            .frames()?
            .into_iter()
            .map(|(event, _)| event)
            .collect();
        assert_eq!(shown, expected, "checkouts lost: {lose_checkouts}");
    }
    Ok(())
}
