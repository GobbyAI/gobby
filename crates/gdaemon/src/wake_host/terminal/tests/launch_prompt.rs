use std::io::Write;
use std::path::Path;

use gobby_agents::capture::TerminalIncarnation;
use gobby_agents::runs::{relaunch as transitions, restart};
use gobby_agents::spawn_resume_metadata::record_provider_native_session;
use gobby_core::admission::{AgentClaims, PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::process_identity::process_birth_identity;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{AdapterExecution, AdmittedDelivery};
use gobby_ingress::envelope::Envelope;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::write::verified_submit::{
    ComposerKey, VerifiedSubmitRequest, VerifiedWrite, VerifiedWriteGuard, reserve_launch_prompt_in,
};
use gobby_terminals::write::{
    BatchOp, LeaseClaim, Outcome, Refusal, SequenceRequest, SequenceStep, WakeRequest, WriteRequest,
};
use gobby_terminals::write_api::TokenLease;
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::engine::pass::Outcome as RuleOutcome;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};

use super::super::launch;
use super::*;
use crate::agent_spawn::{LaunchPlan, Relaunch, SpawnHost, SpawnIo, TerminalHealth};
use crate::front_door::hook_execution::lanes::fixture_lane_handles;
use crate::front_door::hook_execution::{HookExecution, RulePass, receipt_store};
use crate::front_door::hook_runtime::policy::UnboundActivation;
use crate::hook_handlers::test_support::event;
use crate::hub_launch::HubLaunchReply;
use crate::hub_launch::composition::{
    AdmittedLaunch, LaunchIdentity, LaunchOutcome, LaunchReceipt,
};
use crate::node_commands::{ExitReason, Sandbox, SandboxBackend, SandboxMode, SpawnPayload};
use crate::nodes::agents::launch::LaunchFailure;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

const MULTILINE: &str = "first synthetic line\nsecond synthetic line";
const DRAFT_CHECK_LIMIT: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
enum LaunchPromptOutcome {
    Submitted,
    NotReady,
    Unconfirmed,
}

async fn routed_rig(slot: TokenSlot) -> Result<Rig> {
    let rig = Rig::published(ComposerLedger::default()).await?;
    const DEPLOYMENT: &str = "9700000000000033";
    rig.pane
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await;
    rig.pane
        .pool
        .rebind_fence(gobby_core::write_fence::WriteFence::new(DEPLOYMENT, 1));
    let published = rig.published.as_ref().context("published terminal route")?;
    let route = Route::new(Arc::clone(&published.coordinator), slot);
    *published.slot.write().unwrap() = Some(Arc::new(route));
    Ok(rig)
}

async fn launch_rig() -> Result<(Rig, TokenLease)> {
    let slot = TokenSlot::default();
    let lease = slot.install("launch-prompt-fixture".into());
    Ok((routed_rig(slot).await?, lease))
}

async fn target(rig: &Rig, number: u128) -> Result<LaunchIdentity> {
    let (session, terminal) = rig.seat(number).await?;
    let (parent, _) = rig.seat(number + 1000).await?;
    claude(rig, session).await?;
    let run = id(number + 3);
    rig.pane.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                 terminal_id, provider, prompt, status, resume_metadata_json)
         SELECT $1, $2, $3, $4, $5, 'claude', '', 'running',
           jsonb_build_object('native_spawn_phase', 'prompt', 'native_spawn_prompt_terminal_generation', t.attempt_generation)
         FROM terminals t WHERE t.id = $5", &[&run, &LOCAL, &parent, &session, &terminal],
    ).await;
    rig.pane
        .execute(
            "UPDATE terminals SET agent_run_id = $2 WHERE id = $1",
            &[&terminal, &run],
        )
        .await;
    rig.pane
        .execute(
            "UPDATE sessions SET agent_run_id = $2 WHERE id = $1",
            &[&session, &run],
        )
        .await;
    let attempt_id = run;
    rig.pane
        .pool
        .transaction(None, async |tx| {
            let row = gobby_terminals::repository::get_for_update(tx, terminal)
                .await?
                .context("reserved terminal")?;
            reserve_launch_prompt_in(tx, &row, &format!("launch:{attempt_id}")).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    Ok(LaunchIdentity {
        attempt_id,
        machine_id: LOCAL,
        project_id: PROJECT,
        run_id: run,
        child_session_id: session,
        parent_session_id: parent,
        terminal_id: Some(terminal),
    })
}

fn private_prompt(text: &str) -> Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(text.as_bytes())?;
    Ok(file)
}

fn start_event(launch: &LaunchIdentity, mode: &str, source: SessionSource) -> HookEvent {
    let mut start = event(HookEventType::SessionStart);
    start.source = source;
    start.session_id = format!("wake-{}", launch.child_session_id);
    start.project_id = Some(launch.project_id.to_string());
    start.machine_id = Some(launch.machine_id.to_string());
    start.data.insert("source".into(), json!(mode));
    start
}

struct LaunchStartPass {
    oversized_submit_reply: bool,
}

impl RuleDriver for LaunchStartPass {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let context = (self.oversized_submit_reply
                && input.event.event_type == HookEventType::BeforeAgent)
                .then(|| "synthetic context line\n".repeat(20_000));
            Ok(DriverOutcome {
                response: gobby_workflows::event::HookResponse {
                    context,
                    ..Default::default()
                },
                eager_changes: Default::default(),
                staged_effects: Default::default(),
                outcome: RuleOutcome::ZeroMatch,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

impl AdmissionRelease for LaunchStartPass {
    fn release(&mut self) {}
}

#[tokio::test]
async fn admitted_start_reaches_the_launch_registration_through_the_door() -> Result<()> {
    for with_launch_attention in [true, false] {
        let (started, _) = door_start(with_launch_attention, StartCaller::Cli).await?;
        assert_eq!(started, with_launch_attention);
    }
    Ok(())
}

#[tokio::test]
async fn a_run_owned_start_requires_the_verified_run_at_the_launch_registration() -> Result<()> {
    for caller in [
        StartCaller::HeaderOnly,
        StartCaller::HeaderTreatedAsProof,
        StartCaller::OtherRun,
        StartCaller::OtherSession,
        StartCaller::Replay,
        StartCaller::NoPeer,
        StartCaller::Managed,
    ] {
        let (started, confirmed) = door_start(true, caller).await?;
        match caller {
            StartCaller::HeaderTreatedAsProof => {
                // Fabricated typed proof must violate the header-only expectation.
                assert!(started, "the header-only check must catch fabricated proof");
            }
            StartCaller::Managed => {
                assert!(started);
                assert_eq!(confirmed, Some(true));
            }
            _ => assert!(!started, "{caller:?}"),
        }
    }
    Ok(())
}

#[tokio::test]
async fn launch_start_from_a_cli_claim_rejects_a_missing_bound_run() -> Result<()> {
    let (started, _) = door_start(true, StartCaller::ClaimWithoutRun).await?;
    assert!(
        !started,
        "a claim without its bound run must not signal start"
    );
    Ok(())
}

#[tokio::test]
async fn launch_start_from_a_cli_claim_rejects_a_different_bound_run() -> Result<()> {
    let (started, _) = door_start(true, StartCaller::ClaimWithOtherRun).await?;
    assert!(
        !started,
        "a claim bound to another run must not signal start"
    );
    Ok(())
}

#[tokio::test]
async fn launch_submit_does_not_confirm_a_prompt_blocked_by_the_handler() -> Result<()> {
    let (started, confirmed) = door_start(true, StartCaller::BlockedSubmit).await?;
    assert!(started);
    assert_eq!(
        confirmed,
        Some(false),
        "a handler Block must not confirm the prompt"
    );
    Ok(())
}

#[tokio::test]
async fn launch_submit_does_not_confirm_when_the_final_reply_fails() -> Result<()> {
    let (started, confirmed) = door_start(true, StartCaller::ReplyFailure).await?;
    assert!(started);
    assert_eq!(
        confirmed,
        Some(false),
        "a failed final reply must not confirm the prompt"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartCaller {
    Cli,
    CliWithoutClaim,
    CliReplay,
    Managed,
    FreshManaged,
    DifferentLiveOwner,
    HeaderOnly,
    HeaderTreatedAsProof,
    OtherRun,
    OtherSession,
    Replay,
    NoPeer,
    ClaimWithoutRun,
    ClaimWithOtherRun,
    BlockedSubmit,
    ReplyFailure,
}

#[tokio::test]
async fn an_unclaimed_or_replayed_cli_start_does_not_signal_launch() -> Result<()> {
    for caller in [StartCaller::CliWithoutClaim, StartCaller::CliReplay] {
        let (started, _) = door_start(true, caller).await?;
        assert!(!started, "{caller:?}");
    }
    Ok(())
}

#[tokio::test]
async fn fresh_managed_launch_start_uses_the_materialized_peer_identity() -> Result<()> {
    let (started, confirmed) = door_start(true, StartCaller::FreshManaged).await?;
    assert!(started, "a fresh managed row starts without a stored PID");
    assert_eq!(confirmed, Some(true), "only the verified peer may submit");
    Ok(())
}

#[tokio::test]
async fn managed_launch_start_preserves_a_different_live_owner() -> Result<()> {
    let (started, confirmed) = door_start(true, StartCaller::DifferentLiveOwner).await?;
    assert!(
        !started,
        "the existing owner must retain the pending prompt"
    );
    assert_eq!(confirmed, None);
    Ok(())
}

async fn door_start(
    with_launch_attention: bool,
    caller: StartCaller,
) -> Result<(bool, Option<bool>)> {
    let wrong_bound_run = matches!(
        caller,
        StartCaller::ClaimWithoutRun | StartCaller::ClaimWithOtherRun
    );
    let managed = !wrong_bound_run
        && !matches!(
            caller,
            StartCaller::Cli | StartCaller::CliWithoutClaim | StartCaller::CliReplay
        );
    let verified = managed && caller != StartCaller::HeaderOnly;
    let admitted = matches!(
        caller,
        StartCaller::Cli
            | StartCaller::Managed
            | StartCaller::FreshManaged
            | StartCaller::BlockedSubmit
            | StartCaller::ReplyFailure
    );
    let blocked_submit = caller == StartCaller::BlockedSubmit;
    let source = if blocked_submit {
        SessionSource::Grok
    } else {
        SessionSource::Claude
    };
    let mut cli = tokio::process::Command::new("/bin/cat")
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let pid = cli.id().context("test child process")?;
    let birth = process_birth_identity(pid).context("test process identity")?;
    let start = ProcessStart::from_unix_micros((birth.created_at * 1e6).round() as i64);
    let peer = VerifiedSocketPeer::new(
        pid,
        start,
        Some(PeerClaimant::Cli {
            parent_pid: pid,
            cli_pid: pid,
            start,
        }),
    );
    let witness = {
        let (rig, _lease) = launch_rig().await?;
        let identity = target(&rig, 840).await?;
        let other = target(&rig, 860).await?;
        let terminal = identity.terminal_id.context("registered terminal")?;
        let home = tempfile::tempdir()?;
        let context = json!({"parent_pid": pid, "parent_create_time": birth.created_at});
        let (stored_context, reported_context) = match caller {
            StartCaller::FreshManaged => (
                json!({}),
                json!({"parent_pid": pid + 1, "parent_create_time": 1}),
            ),
            StartCaller::DifferentLiveOwner => {
                let owner = process_birth_identity(std::process::id()).context("live owner")?;
                (
                    json!({"parent_pid": std::process::id(), "parent_create_time": owner.created_at}),
                    context,
                )
            }
            _ => (context.clone(), context),
        };
        let external = "launch-door-start";
        let other_external = "launch-door-other";
        rig.pane.execute(
            "UPDATE sessions SET external_id=$2, terminal_context=COALESCE(terminal_context, '{}'::jsonb) || $3 WHERE id=$1",
            &[&identity.child_session_id, &external, &stored_context],
        ).await;
        rig.pane
            .execute(
                "UPDATE sessions SET external_id=$2 WHERE id=$1",
                &[&other.child_session_id, &other_external],
            )
            .await;
        if blocked_submit {
            rig.pane
                .execute(
                    "UPDATE sessions SET source = 'grok' WHERE id = $1",
                    &[&identity.child_session_id],
                )
                .await;
            rig.pane
                .execute(
                    "UPDATE agent_runs SET provider = 'grok' WHERE id = $1",
                    &[&identity.run_id],
                )
                .await;
        }
        if wrong_bound_run {
            let run = (caller == StartCaller::ClaimWithOtherRun).then_some(other.run_id);
            rig.pane
                .execute(
                    "UPDATE sessions SET agent_run_id = $2 WHERE id = $1",
                    &[&identity.child_session_id, &run],
                )
                .await;
        }
        if !admitted && caller != StartCaller::DifferentLiveOwner {
            let marker = json!({"launch:prior": {"launch_prompt_target": terminal}});
            rig.pane
                .execute(
                    "UPDATE terminals SET unresolved_writes=$2 WHERE id=$1",
                    &[&terminal, &marker],
                )
                .await;
        }
        let unresolved = async || -> Result<Value> {
            Ok(rig
                .pane
                .pool
                .get()
                .await?
                .query_one(
                    "SELECT unresolved_writes FROM terminals WHERE id=$1",
                    &[&terminal],
                )
                .await?
                .get(0))
        };
        let initial_latch = unresolved().await?;
        let mut registration = rig
            .host()
            .register_launch_prompt(&identity, source, false, rig.pane.pool.capture_fence())
            .context("production launch registration")?;
        let publisher = Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default()));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut handles = fixture_lane_handles(Arc::clone(&rig.pane.pool), publisher.clone());
        handles.hub = LOCAL;
        handles.home = home.path().to_owned();
        handles.config = config.clone();
        let mut extensions = Extensions::new();
        extensions.insert(RulePass {
            driver: Arc::new(LaunchStartPass {
                oversized_submit_reply: caller == StartCaller::ReplyFailure,
            }),
            tools: handles.tools.clone(),
            activation: Arc::new(UnboundActivation),
            composer: None,
        });
        // The oversized reply can page successfully while it has a carrier.
        if caller != StartCaller::ReplyFailure {
            extensions.insert(receipt_store(Arc::clone(&rig.pane.pool)));
        }
        extensions.insert(handles);
        if with_launch_attention {
            let published = rig.published.as_ref().context("published host")?;
            extensions.insert_shared(Arc::clone(&published.host));
        }
        let door = HookExecution::new(FamilyContext::new(ContextParts {
            publisher,
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&rig.pane.pool)),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        }));
        let (reported_session, reported_external) = if caller == StartCaller::OtherSession {
            (other.child_session_id, other_external)
        } else {
            (identity.child_session_id, external)
        };
        let delivery = |hook_type: &str, input_data: Value, envelope_id: &str| AdmittedDelivery {
            envelope: Envelope {
                hook_type: hook_type.into(),
                source: source.as_str().into(),
                input_data,
                critical: false,
                enqueued_at: None,
                response_capability: json!(1),
            },
            admitted_header: Some(envelope_id.into()),
            live_decision_id: None,
            platform_session_id: managed.then(|| reported_session.to_string()),
            verified_agent: verified.then(|| AgentClaims {
                kind: "run".into(),
                session_id: identity.child_session_id.to_string(),
                project_id: identity.project_id.to_string(),
                machine_id: identity.machine_id.to_string(),
                agent_run_id: Some(
                    if caller == StartCaller::OtherRun {
                        other.run_id
                    } else {
                        identity.run_id
                    }
                    .to_string(),
                ),
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            }),
            key_machine: (!managed && caller != StartCaller::CliWithoutClaim)
                .then(|| LOCAL.to_string()),
            agent_run: managed,
            replayed: matches!(caller, StartCaller::Replay | StartCaller::CliReplay),
            interaction_authority: None,
            peer: (caller != StartCaller::NoPeer).then(|| peer.clone()),
            scope: EpochScope::Local,
            hub: Some(LOCAL),
            deadline: Instant::now() + Duration::from_secs(15),
            admission: Box::new(LaunchStartPass {
                oversized_submit_reply: false,
            }),
        };
        let mut input = json!({
            "session_id": reported_external,
            "project_id": PROJECT,
            "machine_id": LOCAL,
            "cwd": home.path(),
            "hook_event_name": "SessionStart",
            "source": "startup",
            "terminal_context": reported_context,
        });
        let (start_hook, submit_hook) = if blocked_submit {
            ("session_start", "user_prompt_submit")
        } else {
            ("session-start", "user-prompt-submit")
        };
        let outcome = door
            .execute(delivery(
                start_hook,
                input.clone(),
                "n-1767225600000-launch-door",
            ))
            .await;
        if admitted || wrong_bound_run {
            outcome?;
        }
        if admitted {
            assert_eq!(rig.status(identity.child_session_id).await?, "active");
        }
        if caller == StartCaller::DifferentLiveOwner {
            let pin = async || -> Result<Value> {
                Ok(rig.pane.pool.get().await?.query_one(
                    "SELECT jsonb_build_object('parent_pid', terminal_context->'parent_pid',
                                                'parent_create_time', terminal_context->'parent_create_time')
                     FROM sessions WHERE id = $1",
                    &[&identity.child_session_id],
                ).await?.get(0))
            };
            assert_eq!(pin().await?, stored_context);
            assert!(!registration.saw_start());
            let _ = door
                .execute(delivery(
                    start_hook,
                    input.clone(),
                    "n-1767225600001-launch-door-retry",
                ))
                .await;
            assert_eq!(
                pin().await?,
                stored_context,
                "retry preserved the original pin"
            );
        }
        let started = registration.saw_start();
        assert_eq!(unresolved().await?, initial_latch, "{caller:?}");
        assert!(rig.pane.writes().is_empty());
        let confirmed = if matches!(
            caller,
            StartCaller::Managed
                | StartCaller::FreshManaged
                | StartCaller::BlockedSubmit
                | StartCaller::ReplyFailure
        ) {
            let text = if blocked_submit {
                "/gobby help"
            } else {
                MULTILINE
            };
            let file = private_prompt(text)?;
            registration.attach_prompt(file.path().to_owned());
            let prompt =
                registration.deliver(tokio::time::Instant::now() + Duration::from_secs(10));
            tokio::pin!(prompt);
            let result = tokio::select! {
                result = &mut prompt => result,
                () = rig.pane.launch_entered.notified() => {
                    input["hook_event_name"] = json!("UserPromptSubmit");
                    input["prompt"] = json!(text);
                    let result = door.execute(delivery(
                        submit_hook, input, "n-1767225600001-launch-door",
                    )).await;
                    if caller == StartCaller::ReplyFailure {
                        let error = result.err().context("the final CLI reply must fail after the handler")?;
                        assert!(error.to_string().contains("additionalContext queue unavailable"), "{error}");
                    } else if blocked_submit {
                        assert_eq!(result?.response.get("decision"), Some(&json!("block")));
                    } else {
                        result?;
                    }
                    prompt.await
                }
            };
            assert_eq!(rig.pane.kinds(), vec![Kind::Paste, Kind::Key]);
            Some(matches!(result, launch::Delivery::Confirmed(_)))
        } else {
            None
        };
        (started, confirmed)
    };
    drop(cli.stdin.take());
    assert!(cli.wait().await?.success());
    Ok(witness)
}

async fn submit(
    rig: &Rig,
    launch: &LaunchIdentity,
    start: Option<&LaunchIdentity>,
    path: &Path,
) -> Result<LaunchPromptOutcome> {
    let event = start_event(launch, "startup", SessionSource::Claude);
    submit_start(rig, launch, start.map(|start| (start, &event)), path).await
}

async fn submit_start(
    rig: &Rig,
    launch: &LaunchIdentity,
    start: Option<(&LaunchIdentity, &HookEvent)>,
    path: &Path,
) -> Result<LaunchPromptOutcome> {
    let Some((identity, start)) = start.filter(|(identity, _)| *identity == launch) else {
        return Ok(LaunchPromptOutcome::NotReady);
    };
    let resume = start.data.get("source").and_then(Value::as_str) == Some("resume");
    let host = rig.host();
    let Some(mut prompt) =
        host.register_launch_prompt(launch, start.source, resume, rig.pane.pool.capture_fence())
    else {
        return Ok(LaunchPromptOutcome::NotReady);
    };
    host.observe_launch_start(
        identity.child_session_id,
        identity.project_id,
        start,
        identity.run_id,
    );
    if !prompt.saw_start() {
        return Ok(LaunchPromptOutcome::NotReady);
    }
    prompt.attach_prompt(path.to_owned());
    let delivery = prompt.deliver(tokio::time::Instant::now() + launch::PROMPT_WINDOW);
    tokio::pin!(delivery);
    let outcome = tokio::select! {
        delivery = &mut delivery => delivery,
        () = rig.pane.launch_entered.notified() => {
            let mut submitted = event(HookEventType::BeforeAgent);
            submitted.source = start.source;
            let text = rig.pane.writes().into_iter().rev().find_map(|(kind, text)|
                (kind == Kind::Paste).then_some(text)).context("paste preceding Enter")?;
            submitted.data.insert("prompt".into(), json!(text));
            host.observe_launch_submit(identity.child_session_id, identity.project_id, &submitted, identity.run_id);
            delivery.await
        }
    };
    Ok(match outcome {
        launch::Delivery::Confirmed(proof) => {
            rig.pane
                .execute(
                    "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                || '{\"synthetic_metadata_writer\":true}'::jsonb WHERE id = $1",
                    &[&launch.run_id],
                )
                .await;
            for _ in 0..2 {
                let settled = rig
                    .pane
                    .pool
                    .transaction(None, async |tx| {
                        SpawnHost::test_finish_prompt(
                            tx,
                            launch.clone(),
                            &proof.terminal,
                            Some(&proof),
                        )
                        .await
                    })
                    .await?;
                assert!(settled);
            }
            LaunchPromptOutcome::Submitted
        }
        launch::Delivery::OperatorDraft(bound) => {
            let attention = &rig.published.as_ref().context("published host")?.host;
            let spawn = SpawnHost::new(
                Arc::clone(&rig.pane.pool),
                LOCAL,
                Arc::new(PromptStop::default()),
                Duration::ZERO,
            )?
            .with_launch_attention(Some(Arc::clone(attention)));
            spawn
                .test_settle_launch_draft(&prompt, launch.clone(), &bound)
                .await;
            LaunchPromptOutcome::NotReady
        }
        launch::Delivery::NotReady | launch::Delivery::FocusExpired => {
            LaunchPromptOutcome::NotReady
        }
        launch::Delivery::Unconfirmed(_) => LaunchPromptOutcome::Unconfirmed,
    })
}

#[tokio::test]
async fn launch_prompt_pastes_exact_multiline_once_after_its_authenticated_start() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 700).await?;
    let file = private_prompt(MULTILINE)?;
    let mut stale = launch.clone();
    stale.attempt_id = id(710);

    assert_eq!(
        submit(&rig, &launch, None, file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(
        submit(&rig, &launch, Some(&stale), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert!(rig.pane.writes().is_empty());
    assert!(file.path().try_exists()?);

    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::Submitted
    );
    let expected = [
        (Kind::Paste, MULTILINE.to_owned()),
        (Kind::Key, "enter".to_owned()),
    ];
    assert_eq!(rig.pane.writes(), expected);

    let db = rig.pane.pool.get().await?;
    let row = db
        .query_one(
            "SELECT count(*) FROM inter_session_messages
        WHERE from_session = $1 AND to_session = $2 AND message_type = 'agent_started'",
            &[&launch.child_session_id, &launch.parent_session_id],
        )
        .await?;
    assert_eq!(row.get::<_, i64>(0), 1);
    let row = db
        .query_one(
            "SELECT resume_metadata_json FROM agent_runs WHERE id = $1",
            &[&launch.run_id],
        )
        .await?;
    let metadata: Value = row.get(0);
    assert_eq!(metadata["synthetic_metadata_writer"], true);
    assert!(metadata.get("native_spawn_phase").is_none());
    assert!(
        metadata
            .get("native_spawn_prompt_terminal_generation")
            .is_none()
    );
    drop(db);

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(rig.pane.writes(), expected);
    Ok(())
}

#[tokio::test]
async fn confirmed_launch_prompt_settles_after_the_delivery_deadline() -> Result<()> {
    use tokio::time::{Instant, sleep_until, timeout, timeout_at};

    let (rig, _lease) = launch_rig().await?;
    let identity = target(&rig, 705).await?;
    let pool = &rig.pane.pool;
    let host = rig.host();
    let spawn = SpawnHost::new(
        Arc::clone(pool),
        LOCAL,
        Arc::new(PromptStop::default()),
        Duration::ZERO,
    )?;
    let file = private_prompt(MULTILINE)?;
    let mut prompt = host
        .register_launch_prompt(
            &identity,
            SessionSource::Claude,
            false,
            pool.capture_fence(),
        )
        .context("launch registration")?;
    host.observe_launch_start(
        identity.child_session_id,
        identity.project_id,
        &start_event(&identity, "startup", SessionSource::Claude),
        identity.run_id,
    );
    prompt.attach_prompt(file.path().to_owned());

    let deadline = Instant::now() + Duration::from_secs(5);
    let settlement = spawn.test_deliver_and_settle_prompt(&prompt, identity.clone(), deadline);
    tokio::pin!(settlement);
    tokio::select! {
        _ = &mut settlement => anyhow::bail!("the launch ended before Enter"),
        () = rig.pane.launch_entered.notified() => {}
    }
    let mut locker = pool.get().await?;
    let lock = locker.transaction().await?;
    lock.query_one(
        "SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE",
        &[&identity.run_id],
    )
    .await?;
    sleep_until(deadline - Duration::from_secs(1)).await;
    let mut submitted = event(HookEventType::BeforeAgent);
    submitted.source = SessionSource::Claude;
    submitted.data.insert("prompt".into(), json!(MULTILINE));
    host.observe_launch_submit(
        identity.child_session_id,
        identity.project_id,
        &submitted,
        identity.run_id,
    );
    assert!(
        timeout_at(deadline + Duration::from_millis(200), &mut settlement)
            .await
            .is_err(),
        "settlement must remain pending past the delivery deadline"
    );
    lock.rollback().await?;
    assert!(matches!(
        timeout(Duration::from_secs(5), settlement).await?,
        launch::Delivery::Confirmed(_)
    ));
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT resume_metadata_json ->> 'native_spawn_phase',
           (SELECT count(*) FROM inter_session_messages
            WHERE from_session = $2 AND to_session = $3 AND message_type = 'agent_started')
         FROM agent_runs WHERE id = $1",
            &[
                &identity.run_id,
                &identity.child_session_id,
                &identity.parent_session_id,
            ],
        )
        .await?;
    assert_eq!(row.get::<_, Option<String>>(0), None);
    assert_eq!(row.get::<_, i64>(1), 1);
    assert_eq!(rig.pane.kinds(), vec![Kind::Paste, Kind::Key]);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_waits_for_a_real_resume_start_instead_of_clear_or_compact() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 710).await?;
    let file = private_prompt(MULTILINE)?;
    for mode in ["clear", "compact"] {
        let event = start_event(&launch, mode, SessionSource::Claude);
        assert_eq!(
            submit_start(&rig, &launch, Some((&launch, &event)), file.path()).await?,
            LaunchPromptOutcome::NotReady
        );
        assert!(rig.pane.writes().is_empty());
        assert!(file.path().try_exists()?);
    }

    let resume = start_event(&launch, "resume", SessionSource::Claude);
    assert_eq!(
        submit_start(&rig, &launch, Some((&launch, &resume)), file.path()).await?,
        LaunchPromptOutcome::Submitted
    );
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Key, "enter".to_owned()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn unanswered_start_expires_at_the_launch_prompt_deadline() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let identity = target(&rig, 850).await?;
    let file = private_prompt(MULTILINE)?;
    let mut registration = rig
        .host()
        .register_launch_prompt(
            &identity,
            SessionSource::Claude,
            false,
            rig.pane.pool.capture_fence(),
        )
        .context("production launch registration")?;
    registration.attach_prompt(file.path().to_owned());
    tokio::time::pause();
    let result = {
        let started = tokio::time::Instant::now();
        let delivery = registration.deliver(started + launch::PROMPT_WINDOW);
        tokio::pin!(delivery);
        assert!(futures_util::poll!(&mut delivery).is_pending());
        tokio::time::advance(Duration::from_secs(44)).await;
        assert!(futures_util::poll!(&mut delivery).is_pending());
        let result = tokio::time::timeout_at(
            started + Duration::from_secs(45) + Duration::from_millis(2),
            delivery,
        )
        .await;
        tokio::time::resume();
        result
    };
    assert!(matches!(result?, launch::Delivery::NotReady));
    drop(registration);
    assert!(!file.path().try_exists()?);
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn launch_prompt_waits_for_viewer_focus_to_clear() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let identity = target(&rig, 851).await?;
    let terminal = identity.terminal_id.context("bound pane")?;
    let file = private_prompt(MULTILINE)?;
    rig.pane.focus(terminal, true).await;
    assert!(rig.pane.leases.focus_held(terminal).await);

    let submission = submit(&rig, &identity, Some(&identity), file.path());
    tokio::pin!(submission);
    assert!(
        tokio::time::timeout(DRAFT_CHECK_LIMIT, &mut submission)
            .await
            .is_err(),
        "viewer focus must delay the launch prompt instead of ending the run"
    );
    assert!(file.path().try_exists()?);
    assert!(rig.pane.writes().is_empty());

    rig.pane.focus(terminal, false).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), &mut submission).await??,
        LaunchPromptOutcome::Submitted
    );
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Key, "enter".to_owned())
        ]
    );
    Ok(())
}

#[tokio::test]
async fn launch_prompt_expires_unsent_when_viewer_focus_stays_held() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let identity = target(&rig, 852).await?;
    let terminal = identity.terminal_id.context("bound pane")?;
    let file = private_prompt(MULTILINE)?;
    let host = rig.host();
    let mut registration = host
        .register_launch_prompt(
            &identity,
            SessionSource::Claude,
            false,
            rig.pane.pool.capture_fence(),
        )
        .context("production launch registration")?;
    rig.pane.focus(terminal, true).await;
    host.observe_launch_start(
        identity.child_session_id,
        identity.project_id,
        &start_event(&identity, "startup", SessionSource::Claude),
        identity.run_id,
    );
    registration.attach_prompt(file.path().to_owned());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let outcome = {
        let delivery = registration.deliver(deadline);
        tokio::pin!(delivery);
        assert!(
            tokio::time::timeout(DRAFT_CHECK_LIMIT, &mut delivery)
                .await
                .is_err(),
            "focused launch must remain pending before its deadline"
        );
        assert!(rig.pane.writes().is_empty());
        tokio::time::timeout_at(deadline + DRAFT_CHECK_LIMIT, &mut delivery).await?
    };
    assert!(matches!(outcome, launch::Delivery::FocusExpired));
    drop(registration);
    assert!(!file.path().try_exists()?);
    assert!(rig.pane.leases.focus_held(terminal).await);
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn launch_prompt_refuses_synthetic_antigravity_start_until_the_native_start() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 750).await?;
    rig.pane
        .execute(
            "UPDATE sessions SET source = 'agy' WHERE id = $1",
            &[&launch.child_session_id],
        )
        .await;
    let file = private_prompt(MULTILINE)?;
    let native = start_event(&launch, "startup", SessionSource::Agy);
    let mut synthetic = native.clone();
    synthetic
        .metadata
        .insert("_synthetic_session_start".into(), json!(true));

    assert_eq!(
        submit_start(&rig, &launch, Some((&launch, &synthetic)), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert!(rig.pane.writes().is_empty());
    assert!(file.path().try_exists()?);
    assert_eq!(
        submit_start(&rig, &launch, Some((&launch, &native)), file.path()).await?,
        LaunchPromptOutcome::Submitted
    );
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Key, "enter".to_owned()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn launch_prompt_requires_the_submitted_digest_from_its_bound_session() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 760).await?;
    let unrelated = target(&rig, 770).await?;
    let file = private_prompt(MULTILINE)?;
    let source = SessionSource::Claude;
    let host = rig.host();
    let mut prompt = host
        .register_launch_prompt(&launch, source, false, rig.pane.pool.capture_fence())
        .context("launch registration")?;
    host.observe_launch_start(
        launch.child_session_id,
        launch.project_id,
        &start_event(&launch, "startup", source),
        launch.run_id,
    );
    prompt.attach_prompt(file.path().to_owned());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let delivery = prompt.deliver(deadline);
    tokio::pin!(delivery);
    let outcome = tokio::select! {
        outcome = &mut delivery => panic!("launch reached an outcome before Enter: {}", matches!(outcome, launch::Delivery::Confirmed(_))),
        () = rig.pane.launch_entered.notified() => {
            let mut event = event(HookEventType::BeforeAgent);
            event.source = source;
            event.data.insert("prompt".into(), json!(MULTILINE));
            host.observe_launch_submit(unrelated.child_session_id, launch.project_id, &event, unrelated.run_id);
            event.data.insert("prompt".into(), json!("different synthetic prompt"));
            host.observe_launch_submit(launch.child_session_id, launch.project_id, &event, launch.run_id);
            delivery.await
        }
    };
    assert!(matches!(outcome, launch::Delivery::Unconfirmed(_)));
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Key, "enter".to_owned())
        ]
    );
    assert!(!file.path().exists());
    Ok(())
}

#[tokio::test]
async fn launch_prompt_never_sends_enter_or_retries_after_an_uncertain_paste() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 720).await?;
    let file = private_prompt(MULTILINE)?;
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);

    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::Unconfirmed
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    rig.pane.uncertain_paste.store(false, Ordering::SeqCst);
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_pastes_nothing_when_promotion_loses_its_reservation() -> Result<()> {
    struct ReplaceReservation<'a> {
        pane: &'a Pane,
        key: String,
    }

    impl VerifiedWriteGuard for ReplaceReservation<'_> {
        fn allows<'a>(&'a self, terminal: &'a Terminal, write: VerifiedWrite) -> BoxFut<'a, bool> {
            Box::pin(async move {
                assert!(matches!(write, VerifiedWrite::Paste));
                self.pane.execute(
                    "UPDATE terminals SET unresolved_writes = unresolved_writes - $2::text WHERE id = $1",
                    &[&terminal.id, &self.key],
                ).await;
                true
            })
        }
    }

    let (rig, _lease) = launch_rig().await?;
    let identity = target(&rig, 775).await?;
    let terminal_id = identity.terminal_id.context("reserved terminal")?;
    let key = format!("launch:{}", identity.attempt_id);
    let coordinator = &rig
        .published
        .as_ref()
        .context("published host")?
        .coordinator;
    let lease = coordinator.lock_verified_submit(terminal_id).await;
    let outcome = lease
        .submit_launch_prompt(
            VerifiedSubmitRequest {
                terminal_id,
                action_key: key.clone(),
                idempotency_key: key.clone(),
                text: MULTILINE.to_owned(),
            },
            &*rig.pane,
            &ReplaceReservation {
                pane: &rig.pane,
                key,
            },
        )
        .await;
    assert!(matches!(outcome, Err(Refusal::IdempotencyConflict)));
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

struct UnexpectedDispatch;

impl VerifiedWriteGuard for UnexpectedDispatch {
    fn allows<'a>(&'a self, _: &'a Terminal, _: VerifiedWrite) -> BoxFut<'a, bool> {
        panic!("the launch latch must refuse the writer before dispatch");
    }
}

#[tokio::test]
async fn launch_prompt_latch_refuses_composer_wipe_without_disturbing_the_draft() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 796).await?;
    let terminal = launch.terminal_id.context("reserved terminal")?;
    let draft = "operator draft";
    *rig.pane.frame.lock().unwrap() = Some(draft.to_owned());
    let unresolved = async || -> Result<Value> {
        Ok(rig
            .pane
            .pool
            .get()
            .await?
            .query_one(
                "SELECT unresolved_writes FROM terminals WHERE id=$1",
                &[&terminal],
            )
            .await?
            .get(0))
    };
    let before = unresolved().await?;
    let action = format!("launch:{}", launch.attempt_id);
    assert!(before.get(action.as_str()).is_some());
    let coordinator = &rig
        .published
        .as_ref()
        .context("published route")?
        .coordinator;
    let lease = coordinator.lock_verified_submit(terminal).await;
    let result = lease
        .wipe_composer(
            &VerifiedSubmitRequest {
                terminal_id: terminal,
                action_key: "continuation-wipe".into(),
                idempotency_key: "continuation-wipe".into(),
                text: "/continue".into(),
            },
            &*rig.pane,
            &UnexpectedDispatch,
            DRAFT_CHECK_LIMIT,
            Duration::from_millis(10),
        )
        .await;

    assert!(matches!(result, Err(Refusal::Write(error)) if error.code == "launch_prompt_pending"));
    assert!(rig.pane.writes().is_empty());
    assert_eq!(rig.pane.frame.lock().unwrap().as_deref(), Some(draft));
    assert_eq!(unresolved().await?, before);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_latch_refuses_daemon_writers_and_allows_operator_input() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let reserved = target(&rig, 795)
        .await?
        .terminal_id
        .context("reserved terminal")?;
    let launch = target(&rig, 780).await?;
    let terminal = launch.terminal_id.context("bound terminal")?;
    let file = private_prompt(MULTILINE)?;
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::Unconfirmed
    );
    let coordinator = &rig
        .published
        .as_ref()
        .context("published route")?
        .coordinator;
    let action = format!("launch:{}", launch.attempt_id);
    assert!(matches!(
        coordinator.observe_resolved(terminal, &action).await,
        Err(Refusal::IdempotencyConflict)
    ));
    let step = Step {
        kind: Kind::Key,
        payload: "enter".into(),
        submit: true,
    };
    let refused = |result| matches!(result, Err(Refusal::Write(error)) if error.code == "launch_prompt_pending");
    let mut write = WriteRequest {
        terminal_id: reserved,
        action_key: "ordinary-key".into(),
        origin: Origin::Daemon,
        step: step.clone(),
        lease: None,
        idempotency_key: None,
        fence: None,
    };
    assert!(refused(coordinator.write(write.clone()).await));
    rig.pane.focus(reserved, true).await;
    let (attachment, _) = rig.pane.viewers.lock().await[&reserved];
    let mut input = write.clone();
    input.origin = Origin::Operator;
    input.step = Step {
        kind: Kind::Input,
        payload: "operator input under reservation".into(),
        submit: false,
    };
    input.lease = Some(LeaseClaim {
        attachment_id: attachment.id,
        generation: attachment.generation,
    });
    assert_eq!(coordinator.write(input).await?, Outcome::Delivered);
    write.terminal_id = terminal;
    assert!(refused(coordinator.write(write.clone()).await));
    assert!(refused(
        coordinator
            .run_sequence(SequenceRequest {
                terminal_id: terminal,
                action_key: "sequence".into(),
                origin: Origin::Daemon,
                lease: None,
                latch: true,
                steps: vec![SequenceStep::Write(step.clone())],
                fence: None,
            })
            .await
            .result
    ));
    let mut batch = coordinator
        .run_native_wake_batch(vec![WakeRequest {
            terminal_id: terminal,
            result_id: "result".into(),
            clear_action_key: "clear-wake".into(),
            wake_action_key: "wake".into(),
            operations: vec![BatchOp {
                kind: Kind::Key,
                payload: "enter".into(),
                delay_ms: 0,
            }],
            fence: None,
        }])
        .await?;
    assert_eq!(
        batch
            .pop()
            .context("wake batch result")?
            .outcome
            .expect_err("launch latch refusal")
            .code,
        "launch_prompt_pending"
    );
    let lease = coordinator.lock_verified_submit(terminal).await;
    let key = lease
        .composer_key(
            &VerifiedSubmitRequest {
                terminal_id: terminal,
                action_key: "composer-key".into(),
                idempotency_key: "composer-key".into(),
                text: String::new(),
            },
            ComposerKey::Enter,
            &*rig.pane,
            &UnexpectedDispatch,
        )
        .await;
    assert!(matches!(key, Err(Refusal::Write(error)) if error.code == "launch_prompt_pending"));
    drop(lease);
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Input, "operator input under reservation".into()),
        ]
    );

    rig.pane.focus(terminal, true).await;
    let (attachment, _) = rig.pane.viewers.lock().await[&terminal];
    write.origin = Origin::Operator;
    write.step = Step {
        kind: Kind::Input,
        payload: "operator input".into(),
        submit: false,
    };
    write.lease = Some(LeaseClaim {
        attachment_id: attachment.id,
        generation: attachment.generation,
    });
    assert_eq!(coordinator.write(write).await?, Outcome::Delivered);
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Input, "operator input under reservation".into()),
            (Kind::Input, "operator input".into())
        ]
    );
    assert!(matches!(
        coordinator.observe_resolved(terminal, &action).await,
        Err(Refusal::IdempotencyConflict)
    ));
    Ok(())
}

#[tokio::test]
async fn launch_prompt_withholds_enter_when_a_draft_arrives_after_paste() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 785).await?;
    let terminal = launch.terminal_id.context("bound terminal")?;
    let file = private_prompt(MULTILINE)?;
    Pane::arm(&rig.pane.after_paste, Interrupt::Draft(terminal));

    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::Unconfirmed
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    assert!(matches!(
        rig.ledger(terminal).await,
        ComposerRead::Draft { .. }
    ));
    assert_eq!(
        rig.pane.frame.lock().unwrap().as_deref(),
        Some("operator draft")
    );
    assert!(!file.path().exists());
    Ok(())
}

#[tokio::test]
async fn launch_prompt_remains_consumed_after_interruption_between_paste_and_enter() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 730).await?;
    let file = private_prompt(MULTILINE)?;
    Pane::arm(&rig.pane.after_paste, Interrupt::HoldPasteReceipt);
    {
        let submit = submit(&rig, &launch, Some(&launch), file.path());
        tokio::pin!(submit);
        tokio::select! {
            result = &mut submit => anyhow::bail!("launch prompt finished before pasting: {result:?}"),
            held = tokio::time::timeout(STAGE, rig.pane.paste_held.notified()) => {
                held.context("the host pasted the prompt and held the receipt")?;
            }
        }
    }
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    assert!(
        !file.path().try_exists()?,
        "consumption precedes terminal I/O"
    );

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_refuses_a_lease_lost_before_paste() -> Result<()> {
    let slot = TokenSlot::default();
    let lease = slot.install("launch-prompt-fixture".into());
    let rig = routed_rig(slot.clone()).await?;
    let launch = target(&rig, 770).await?;
    let file = private_prompt(MULTILINE)?;
    let start = start_event(&launch, "startup", SessionSource::Claude);
    drop(lease);
    assert!(slot.current().is_none());

    let outcome = submit_start(&rig, &launch, Some((&launch, &start)), file.path()).await?;

    assert_eq!(outcome, LaunchPromptOutcome::NotReady);
    assert!(rig.pane.writes().is_empty());
    assert!(file.path().try_exists()?);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_withholds_enter_and_replay_after_a_lease_lost_during_paste() -> Result<()> {
    let slot = TokenSlot::default();
    let lease = slot.install("launch-prompt-fixture".into());
    let rig = routed_rig(slot.clone()).await?;
    let launch = target(&rig, 780).await?;
    let file = private_prompt(MULTILINE)?;
    let start = start_event(&launch, "startup", SessionSource::Claude);
    Pane::arm(&rig.pane.after_paste, Interrupt::HoldPasteReceipt);

    let send = submit_start(&rig, &launch, Some((&launch, &start)), file.path());
    tokio::pin!(send);
    tokio::select! {
        result = &mut send => anyhow::bail!("launch prompt finished before its paste: {result:?}"),
        held = tokio::time::timeout(STAGE, rig.pane.paste_held.notified()) => {
            held.context("the host pasted the prompt and held the receipt")?;
        }
    }
    let _replacement = slot.install("replacement-launch-lease".into());
    drop(lease);
    assert!(slot.current().is_some());
    rig.pane.paste_resumed.notify_one();

    assert_eq!(
        tokio::time::timeout(STAGE, &mut send).await??,
        LaunchPromptOutcome::Unconfirmed
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    assert!(!file.path().try_exists()?);

    let terminal = launch.terminal_id.context("bound terminal")?;
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::NotReady
    );
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[derive(Default)]
struct PromptStop(StdMutex<Vec<(Uuid, Uuid, i32)>>);

impl SpawnIo for PromptStop {
    fn node_connected(&self, _: Uuid) -> bool {
        false
    }

    fn launch<'a>(
        &'a self,
        _: AdmittedLaunch<'a>,
        _: tokio::time::Instant,
    ) -> BoxFut<'a, LaunchReceipt> {
        panic!("launch prompt retirement must never launch again");
    }

    fn health(&self, _: Uuid, _: Uuid) -> BoxFut<'_, TerminalHealth> {
        panic!("launch prompt retirement already knows the terminal incarnation");
    }

    fn compensate(&self, _: Uuid, _: bool) -> BoxFut<'_, bool> {
        Box::pin(async { true })
    }

    fn stop_unsettled_launch(&self, run: Uuid, terminal: TerminalIncarnation) -> BoxFut<'_, bool> {
        self.0
            .lock()
            .unwrap()
            .push((run, terminal.terminal_id, terminal.attempt_generation));
        Box::pin(async { true })
    }

    fn credential_authority_roots(&self) -> BoxFut<'_, Option<Vec<String>>> {
        Box::pin(async { None })
    }

    fn sandbox_settings(&self) -> Option<Arc<serde_json::Map<String, Value>>> {
        None
    }

    fn local_endpoint<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<crate::agent_spawn::SpawnEndpoint>, &'static str>> {
        panic!("launch prompt retirement prepares no endpoint");
    }
}

#[tokio::test]
async fn launch_prompt_restart_stops_the_old_attempt_and_never_stops_a_successor() -> Result<()> {
    #[derive(Default)]
    struct PauseBeforePaste {
        calls: AtomicUsize,
        promoted: Notify,
    }

    impl VerifiedWriteGuard for PauseBeforePaste {
        fn allows<'a>(&'a self, _: &'a Terminal, write: VerifiedWrite) -> BoxFut<'a, bool> {
            Box::pin(async move {
                assert!(matches!(write, VerifiedWrite::Paste));
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    return true;
                }
                self.promoted.notify_one();
                std::future::pending().await
            })
        }
    }

    let (rig, _lease) = launch_rig().await?;
    let original = target(&rig, 800).await?;
    let exact = target(&rig, 810).await?;
    let cold = target(&rig, 820).await?;
    let promoted = target(&rig, 830).await?;
    let replaced_terminal = original.terminal_id.context("original terminal")?;
    let exact_terminal = exact.terminal_id.context("exact terminal")?;
    let cold_terminal = cold.terminal_id.context("cold terminal")?;
    let promoted_terminal = promoted.terminal_id.context("promoted terminal")?;
    let pool = &rig.pane.pool;
    let before = pool
        .read_snapshot(async |tx| gobby_terminals::repository::get(tx, exact_terminal).await)
        .await?
        .context("exact row")?;
    let promoted_row = pool
        .read_snapshot(async |tx| gobby_terminals::repository::get(tx, promoted_terminal).await)
        .await?
        .context("promoted row")?;
    rig.pane
        .execute(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = $1",
            &[&replaced_terminal],
        )
        .await;
    {
        let coordinator = &rig
            .published
            .as_ref()
            .context("published host")?
            .coordinator;
        let lease = coordinator.lock_verified_submit(promoted_terminal).await;
        let guard = PauseBeforePaste::default();
        let dispatch = lease.submit_launch_prompt(
            VerifiedSubmitRequest {
                terminal_id: promoted_terminal,
                action_key: format!("launch:{}", promoted.attempt_id),
                idempotency_key: promoted.attempt_id.to_string(),
                text: MULTILINE.to_owned(),
            },
            &*rig.pane,
            &guard,
        );
        tokio::pin!(dispatch);
        tokio::select! {
            outcome = &mut dispatch => anyhow::bail!("dispatch finished before the paste boundary: {outcome:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), guard.promoted.notified()) => result?,
        }
        assert!(rig.pane.writes().is_empty());
    }
    let file = private_prompt(MULTILINE)?;
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);
    assert_eq!(
        submit(&rig, &exact, Some(&exact), file.path()).await?,
        LaunchPromptOutcome::Unconfirmed
    );

    let stop = Arc::new(PromptStop::default());
    let restarted = SpawnHost::new(Arc::clone(pool), LOCAL, stop.clone(), Duration::ZERO)?;
    restarted.test_recover_launches().await;
    restarted.test_recover_launches().await;
    let mut stops = stop.0.lock().unwrap().clone();
    stops.sort_unstable();
    assert_eq!(
        stops,
        [
            (exact.run_id, exact_terminal, before.attempt_generation),
            (
                promoted.run_id,
                promoted_terminal,
                promoted_row.attempt_generation
            ),
        ]
    );
    let db = pool.get().await?;
    let row = db
        .query_one(
            "SELECT state FROM terminals WHERE id = $1",
            &[&replaced_terminal],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "live");
    let row = db
        .query_one(
            "SELECT state FROM terminals WHERE id = $1",
            &[&cold_terminal],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "live");
    let row = db
        .query_one(
            "SELECT count(*) FROM inter_session_messages
        WHERE from_session IN ($1, $2, $3, $4) AND message_type = 'agent_launch_prompt_failed'",
            &[
                &original.child_session_id,
                &exact.child_session_id,
                &cold.child_session_id,
                &promoted.child_session_id,
            ],
        )
        .await?;
    assert_eq!(row.get::<_, i64>(0), 4);
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_recovery_preserves_a_pane_with_an_unsettled_draft() -> Result<()> {
    assert_eq!(recover_launch_with_unsettled_draft(false).await?, (1, 1));
    Ok(())
}

#[tokio::test]
async fn launch_prompt_current_generation_recovers_an_unsettled_draft() -> Result<()> {
    assert_eq!(recover_launch_with_unsettled_draft(true).await?, (1, 1));
    Ok(())
}

async fn recover_launch_with_unsettled_draft(same_generation: bool) -> Result<(i64, i64)> {
    let (rig, _lease) = launch_rig().await?;
    let identity = target(&rig, 825).await?;
    let terminal = identity.terminal_id.context("bound terminal")?;
    let pool = &rig.pane.pool;
    let file = private_prompt(MULTILINE)?;
    rig.pane.fire(Interrupt::Draft(terminal)).await;
    let mut prompt = rig
        .host()
        .register_launch_prompt(
            &identity,
            SessionSource::Claude,
            false,
            pool.capture_fence(),
        )
        .context("register the original launch")?;
    rig.host().observe_launch_start(
        identity.child_session_id,
        identity.project_id,
        &start_event(&identity, "startup", SessionSource::Claude),
        identity.run_id,
    );
    prompt.attach_prompt(file.path().to_owned());
    assert!(matches!(
        prompt
            .deliver(tokio::time::Instant::now() + DRAFT_CHECK_LIMIT)
            .await,
        launch::Delivery::OperatorDraft(_)
    ));
    assert!(rig.pane.writes().is_empty());
    let stop = Arc::new(PromptStop::default());
    let attention = &rig.published.as_ref().context("published host")?.host;
    let recovering = SpawnHost::new(Arc::clone(pool), LOCAL, stop.clone(), Duration::ZERO)?
        .with_launch_attention(Some(Arc::clone(attention)));
    if same_generation {
        rig.pane.execute(
            "UPDATE agent_runs SET updated_at = now() - interval '2 minutes',
                 resume_metadata_json = resume_metadata_json || jsonb_build_object('spawn_host_generation', $2::text)
             WHERE id = $1",
            &[&identity.run_id, &recovering.test_generation().to_string()],
        ).await;
        recovering.test_recover_launches().await;
        let row = pool.get().await?.query_one(
            "SELECT status, resume_metadata_json ->> 'native_spawn_phase' FROM agent_runs WHERE id = $1",
            &[&identity.run_id],
        ).await?;
        assert_eq!(row.get::<_, &str>(0), "running");
        assert_eq!(row.get::<_, &str>(1), "prompt");
        drop(prompt);
        recovering.test_recover_launches().await;
    } else {
        drop(prompt);
        let concurrent = SpawnHost::new(Arc::clone(pool), LOCAL, stop.clone(), Duration::ZERO)?
            .with_launch_attention(Some(Arc::clone(attention)));
        tokio::join!(
            recovering.test_recover_launches(),
            concurrent.test_recover_launches()
        );
    }

    assert!(
        stop.0.lock().unwrap().is_empty(),
        "recovery stopped an untouched draft"
    );
    assert!(rig.pane.writes().is_empty());
    assert_eq!(
        rig.pane.frame.lock().unwrap().as_deref(),
        Some("operator draft")
    );
    assert!(!file.path().try_exists()?);
    let db = pool.get().await?;
    let row = db
        .query_one(
            "SELECT r.status, t.state, r.resume_metadata_json ->> 'native_spawn_phase',
          (SELECT count(*) FROM inter_session_messages WHERE from_session = $2 AND to_session = $3),
          (SELECT count(*) FROM attention_states WHERE entry_id = $4)
         FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id WHERE r.id = $1",
            &[
                &identity.run_id,
                &identity.child_session_id,
                &identity.parent_session_id,
                &format!(
                    "launch-prompt:{}:{}",
                    identity.child_session_id, identity.run_id
                ),
            ],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "error");
    assert_eq!(row.get::<_, String>(1), "live");
    assert!(row.get::<_, Option<String>>(2).is_none());
    Ok((row.get(3), row.get(4)))
}

#[tokio::test]
async fn launch_prompt_retries_draft_settlement_until_commit_or_lease_loss() -> Result<()> {
    for lose_lease in [false, true] {
        let (rig, lease) = launch_rig().await?;
        let pool = &rig.pane.pool;
        let host = &rig.published.as_ref().context("published host")?.host;
        let identity = target(&rig, 875).await?;
        let terminal = identity.terminal_id.context("bound pane")?;
        let stop = Arc::new(PromptStop::default());
        let spawn = SpawnHost::new(Arc::clone(pool), LOCAL, stop.clone(), Duration::ZERO)?
            .with_launch_attention(Some(Arc::clone(host)));
        rig.pane.fire(Interrupt::Draft(terminal)).await;
        let prompt = host
            .register_launch_prompt(
                &identity,
                SessionSource::Claude,
                false,
                pool.capture_fence(),
            )
            .context("launch registration")?;
        host.observe_launch_start(
            identity.child_session_id,
            identity.project_id,
            &start_event(&identity, "startup", SessionSource::Claude),
            identity.run_id,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let launch::Delivery::OperatorDraft(bound) = prompt.deliver(deadline).await else {
            anyhow::bail!("the operator draft was not observed immediately");
        };
        let mut locker = pool.get().await?;
        let lock = locker.transaction().await?;
        lock.query_one(
            "SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&identity.run_id],
        )
        .await?;
        let settlement = spawn.test_settle_launch_draft(&prompt, identity.clone(), &bound);
        tokio::pin!(settlement);
        // Hold the row across the two-second transaction bound and the prompt deadline.
        assert!(
            tokio::time::timeout_at(deadline + Duration::from_millis(200), &mut settlement)
                .await
                .is_err()
        );
        if lose_lease {
            drop(lease);
        }
        lock.rollback().await?;
        tokio::time::timeout(Duration::from_secs(5), &mut settlement).await?;
        let row = pool.get().await?.query_one(
            "SELECT t.state, t.unresolved_writes, r.resume_metadata_json ->> 'native_spawn_phase',
               (SELECT count(*) FROM inter_session_messages WHERE from_session = $2 AND to_session = $3),
               (SELECT count(*) FROM attention_states WHERE entry_id = $4)
             FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id WHERE r.id = $1",
            &[&identity.run_id, &identity.child_session_id, &identity.parent_session_id,
              &format!("launch-prompt:{}:{}", identity.child_session_id, identity.run_id)],
        ).await?;
        assert_eq!(row.get::<_, String>(0), "live");
        let phase: Option<&str> = row.get(2);
        assert_eq!(phase, lose_lease.then_some("prompt"));
        assert_eq!(
            (row.get::<_, i64>(3), row.get::<_, i64>(4)),
            if lose_lease { (0, 0) } else { (1, 1) }
        );
        assert_eq!(row.get::<_, Value>(1) == json!({}), !lose_lease);
        assert!(stop.0.lock().unwrap().is_empty());
        assert!(rig.pane.writes().is_empty());
        assert_eq!(
            rig.pane.frame.lock().unwrap().as_deref(),
            Some("operator draft")
        );
    }
    Ok(())
}

#[tokio::test]
async fn launch_draft_settlement_returns_when_its_pane_is_replaced() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let pool = &rig.pane.pool;
    let host = &rig.published.as_ref().context("published host")?.host;
    let identity = target(&rig, 876).await?;
    let terminal = identity.terminal_id.context("bound pane")?;
    let stop = Arc::new(PromptStop::default());
    let spawn = SpawnHost::new(Arc::clone(pool), LOCAL, stop.clone(), Duration::ZERO)?
        .with_launch_attention(Some(Arc::clone(host)));
    rig.pane.fire(Interrupt::Draft(terminal)).await;
    let prompt = host
        .register_launch_prompt(
            &identity,
            SessionSource::Claude,
            false,
            pool.capture_fence(),
        )
        .context("launch registration")?;
    host.observe_launch_start(
        identity.child_session_id,
        identity.project_id,
        &start_event(&identity, "startup", SessionSource::Claude),
        identity.run_id,
    );
    let deadline = tokio::time::Instant::now() + DRAFT_CHECK_LIMIT;
    let launch::Delivery::OperatorDraft(bound) = prompt.deliver(deadline).await else {
        anyhow::bail!("expected the old pane's operator draft");
    };
    let outgoing_messages = async || -> Result<Vec<Uuid>> {
        Ok(pool
            .get()
            .await?
            .query(
                "SELECT id FROM inter_session_messages WHERE from_session = $1 ORDER BY id",
                &[&identity.child_session_id],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect())
    };
    let messages_before_replacement = outgoing_messages().await?;
    rig.pane
        .execute(
            "UPDATE terminals SET attempt_generation = attempt_generation + 1 WHERE id = $1",
            &[&terminal],
        )
        .await;
    tokio::time::timeout(
        DRAFT_CHECK_LIMIT,
        spawn.test_settle_launch_draft(&prompt, identity.clone(), &bound),
    )
    .await
    .context("a definite replacement must terminate draft settlement")?;

    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT r.error, r.resume_metadata_json ->> 'native_spawn_phase', t.attempt_generation
         FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id WHERE r.id = $1",
            &[&identity.run_id],
        )
        .await?;
    assert_eq!(row.get::<_, Option<String>>(0), None);
    assert_eq!(row.get::<_, Option<&str>>(1), Some("prompt"));
    assert_eq!(row.get::<_, i32>(2), bound.attempt_generation + 1);
    assert_eq!(outgoing_messages().await?, messages_before_replacement);
    assert!(stop.0.lock().unwrap().is_empty());
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn launch_prompt_recovers_pending_attention_without_reopening_a_dismissal() -> Result<()> {
    const REASON: &str = "agent_running_without_launch_prompt_operator_draft";
    let (rig, _lease) = launch_rig().await?;
    let pool = &rig.pane.pool;
    let host = &rig.published.as_ref().context("published host")?.host;
    let attention = &host
        .terminal
        .as_ref()
        .context("terminal handles")?
        .attention;
    let stop = Arc::new(PromptStop::default());
    let restarted = SpawnHost::new(Arc::clone(pool), LOCAL, stop.clone(), Duration::ZERO)?
        .with_launch_attention(Some(Arc::clone(host)));
    let concurrent = SpawnHost::new(Arc::clone(pool), LOCAL, stop.clone(), Duration::ZERO)?
        .with_launch_attention(Some(Arc::clone(host)));
    for (offset, state) in ["missing", "open", "dismissed", "successor"]
        .into_iter()
        .enumerate()
    {
        let identity = target(&rig, 900 + 10 * offset as u128).await?;
        let terminal = identity.terminal_id.context("reserved pane")?;
        let bound = pool
            .read_snapshot(async |tx| gobby_terminals::repository::get(tx, terminal).await)
            .await?
            .as_ref()
            .map(TerminalIncarnation::from)
            .context("terminal row")?;
        let db = pool.get().await?;
        let key = format!(
            "launch-prompt:{}:{}",
            identity.child_session_id, identity.run_id
        );
        assert!(
            pool.transaction(None, async |tx| {
                SpawnHost::test_finish_prompt(tx, identity.clone(), &bound, None).await
            })
            .await?
        );
        let mut old_episode = None;
        if matches!(state, "open" | "dismissed") {
            assert!(
                host.publish_launch_prompt_attention(&identity, REASON)
                    .await
            );
            let old: String = db
                .query_one(
                    "SELECT attention_id FROM attention_states WHERE entry_id = $1",
                    &[&key],
                )
                .await?
                .get(0);
            if state == "dismissed" {
                attention.clear_episode(&key, &old, REASON).await?;
            }
            old_episode = Some(old);
        }
        let successor = json!({"launch:successor": {"launch_prompt_target": "reserved"}});
        if state == "successor" {
            rig.pane.execute(
                "UPDATE terminals SET attempt_generation = attempt_generation + 1, unresolved_writes = $2 WHERE id = $1",
                &[&terminal, &successor],
            ).await;
        }
        tokio::join!(
            restarted.test_recover_launches(),
            concurrent.test_recover_launches()
        );
        let current = db
            .query_opt(
                "SELECT attention_id, state FROM attention_states WHERE entry_id = $1",
                &[&key],
            )
            .await?;
        if state == "successor" {
            assert!(
                current.is_none(),
                "the old run cannot publish for the successor"
            );
        } else {
            let current = current.context("one durable attention entry")?;
            if let Some(old) = old_episode {
                assert_eq!(current.get::<_, String>(0), old);
            }
            assert_eq!(
                current.get::<_, Option<&str>>(1),
                (state != "dismissed").then_some("blocked")
            );
        }
        let row = db.query_one(
            "SELECT t.unresolved_writes, r.resume_metadata_json ->> 'native_spawn_phase',
               (SELECT count(*) FROM inter_session_messages WHERE from_session = $2 AND to_session = $3)
             FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id WHERE r.id = $1",
            &[&identity.run_id, &identity.child_session_id, &identity.parent_session_id],
        ).await?;
        let expected_latch = if state == "successor" {
            successor
        } else {
            json!({})
        };
        assert_eq!(row.get::<_, Value>(0), expected_latch);
        assert!(row.get::<_, Option<String>>(1).is_none());
        assert_eq!(row.get::<_, i64>(2), 1);
    }
    assert!(stop.0.lock().unwrap().is_empty());
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn unconfirmed_launch_prompt_ends_the_run_with_a_prompt_neutral_reason() -> Result<()> {
    const REASON: &str = "launch_prompt_submission_unconfirmed";

    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 790).await?;
    let terminal = launch.terminal_id.context("bound terminal")?;
    let terminal_row = rig
        .pane
        .pool
        .read_snapshot(async |tx| gobby_terminals::repository::get(tx, terminal).await)
        .await?
        .context("terminal row")?;
    let stop = Arc::new(PromptStop::default());
    let spawn = SpawnHost::new(
        Arc::clone(&rig.pane.pool),
        LOCAL,
        stop.clone(),
        Duration::ZERO,
    )?;
    let file = private_prompt(MULTILINE)?;
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);

    let trace = tempfile::NamedTempFile::new()?;
    let writer = trace.reopen()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.try_clone().expect("clone fixture log writer"))
        .finish();
    let outcome = {
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let outcome = submit(&rig, &launch, Some(&launch), file.path()).await?;
        for _ in 0..2 {
            spawn
                .test_end_unsubmitted_launch(
                    launch.clone(),
                    TerminalIncarnation::from(&terminal_row),
                )
                .await;
        }
        outcome
    };
    let row = rig
        .pane
        .pool
        .get()
        .await?
        .query_one(
            "SELECT status, error, completed_at IS NOT NULL FROM agent_runs WHERE id = $1",
            &[&launch.run_id],
        )
        .await?;
    let status: String = row.get(0);
    let reason: Option<String> = row.get(1);
    let completed: bool = row.get(2);
    let log = std::fs::read_to_string(trace.path())?;

    assert_eq!(outcome, LaunchPromptOutcome::Unconfirmed);
    assert_eq!(
        (status.as_str(), reason.as_deref(), completed),
        ("error", Some(REASON), true)
    );
    assert!(log.contains(REASON));
    assert!(!file.path().exists());
    assert_eq!(
        *stop.0.lock().unwrap(),
        [(launch.run_id, terminal, terminal_row.attempt_generation)]
    );
    let receipt = rig.pane.pool.get().await?.query_one(
        "SELECT count(*) FROM inter_session_messages WHERE from_session = $1 AND to_session = $2
           AND message_type = 'agent_launch_prompt_failed' AND metadata_json ->> 'error_code' = $3",
        &[&launch.child_session_id, &launch.parent_session_id, &REASON],
    ).await?;
    assert_eq!(receipt.get::<_, i64>(0), 1);
    for marker in MULTILINE.lines() {
        assert!(!log.contains(marker));
    }
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    Ok(())
}

/// Launches a successor that reports its resumed start, and records what ends it.
struct RelaunchIo {
    host: Arc<NativeAttentionHost>,
    pane: Arc<Pane>,
    prompt: std::path::PathBuf,
    /// The first launch starts its process but its reply is lost, and no other is prepared.
    lose_reply: bool,
    /// The operator types into the pane as soon as it is live.
    draft: AtomicBool,
    /// The parked run whose successor's first hook finishes the hand-off before the reply.
    first_hook: StdMutex<Option<Uuid>>,
    launched: StdMutex<Vec<LaunchIdentity>>,
    stopped: PromptStop,
    revoked: StdMutex<Vec<Uuid>>,
}

impl SpawnIo for RelaunchIo {
    fn node_connected(&self, _: Uuid) -> bool {
        false
    }

    fn local_endpoint<'a>(
        &'a self,
        _: Uuid,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<crate::agent_spawn::SpawnEndpoint>, &'static str>> {
        Box::pin(async { Ok(None) })
    }

    fn launch<'a>(
        &'a self,
        launch: AdmittedLaunch<'a>,
        _: tokio::time::Instant,
    ) -> BoxFut<'a, LaunchReceipt> {
        Box::pin(async move {
            let identity = launch.identity;
            let terminal = identity.terminal_id.expect("a terminal for the successor");
            let key = terminal.to_string();
            let live = self
                .pane
                .pool
                .transaction(None, async |tx| {
                    let locator = format!("native:{EPOCH}:{key}");
                    gobby_terminals::repository::promote_live_in(
                        tx, terminal, &key, &locator, EPOCH,
                    )
                    .await
                    .map_err(anyhow::Error::from)
                })
                .await
                .expect("the successor's terminal goes live");
            assert!(live);
            self.pane.ledger.lock().await.record_spawn(&key, EPOCH);
            self.host.observe_launch_start(
                identity.child_session_id,
                identity.project_id,
                &start_event(&identity, "resume", SessionSource::Claude),
                identity.run_id,
            );
            self.launched.lock().unwrap().push(identity.clone());
            if self.draft.load(Ordering::SeqCst) {
                self.pane.fire(Interrupt::Draft(terminal)).await;
            }
            let hook = self.first_hook.lock().unwrap().take();
            if let Some(original) = hook {
                // The write of the first hook.
                let relaunch = transitions::Relaunch {
                    original,
                    successor: identity.run_id,
                    child_session: identity.child_session_id,
                };
                transitions::finalize(&self.pane.pool, relaunch)
                    .await
                    .expect("the first hook finishes the hand-off");
            }
            if self.lose_reply {
                return LaunchReceipt {
                    identity,
                    outcome: LaunchOutcome::InDoubt,
                };
            }
            let reply = HubLaunchReply {
                success: true,
                run_id: identity.run_id.to_string(),
                child_session_id: Some(identity.child_session_id.to_string()),
                status: "running".to_owned(),
                pid: Some(4242),
                backend: Some("native".to_owned()),
                error: None,
                error_detail: None,
                message: None,
                codex_session_id: None,
                terminal_id: Some(key),
                locator: None,
                retryable_infrastructure: false,
                prior_attempt: None,
            };
            LaunchReceipt {
                identity,
                outcome: LaunchOutcome::HubReply(Box::new(reply)),
            }
        })
    }

    fn health(&self, _: Uuid, _: Uuid) -> BoxFut<'_, TerminalHealth> {
        assert!(
            self.lose_reply,
            "a direct relaunch knows the terminal it launched"
        );
        Box::pin(async { TerminalHealth::Live })
    }

    fn prepare_hub<'a>(
        &'a self,
        _: &'a SpawnPayload,
        cwd: &'a str,
    ) -> BoxFut<'a, Result<LaunchPlan, LaunchFailure>> {
        Box::pin(async move {
            if self.lose_reply && !self.launched.lock().unwrap().is_empty() {
                return Err(LaunchFailure::new(ExitReason::PrepareFailed, ""));
            }
            let mut plan = LaunchPlan::new(Vec::new(), Default::default(), cwd.to_owned());
            plan.prompt_path = Some(self.prompt.clone());
            Ok(plan)
        })
    }

    fn compensate(&self, run: Uuid, _: bool) -> BoxFut<'_, bool> {
        self.revoked.lock().unwrap().push(run);
        Box::pin(async { true })
    }

    fn stop_unsettled_launch(&self, run: Uuid, terminal: TerminalIncarnation) -> BoxFut<'_, bool> {
        self.stopped.stop_unsettled_launch(run, terminal)
    }

    fn credential_authority_roots(&self) -> BoxFut<'_, Option<Vec<String>>> {
        Box::pin(async { Some(Vec::new()) })
    }

    fn sandbox_settings(&self) -> Option<Arc<serde_json::Map<String, Value>>> {
        None
    }
}

/// The child session, its parked run and the checkout that run needs.
async fn parked_run(rig: &Rig) -> Result<(Uuid, Uuid, tempfile::TempDir)> {
    let pool = &rig.pane.pool;
    let (child, old_terminal) = rig.seat(940).await?;
    let (parent, _) = rig.seat(1940).await?;
    claude(rig, child).await?;
    let original = id(943);
    let workspace = tempfile::tempdir()?;
    let sandbox = Sandbox {
        enabled: true,
        backend: SandboxBackend::Srt,
        mode: SandboxMode::Permissive,
        allow_network: false,
        extra_read_paths: Vec::new(),
        extra_write_paths: Vec::new(),
        extra_deny_read_paths: Vec::new(),
        extra_deny_write_paths: Vec::new(),
        allowed_domains: Vec::new(),
        denied_domains: Vec::new(),
        allow_git_network: false,
        allow_package_registries: false,
        allow_unix_sockets: Vec::new(),
    };
    let metadata = json!({
        "provider": "claude",
        "cwd": workspace.path(),
        "project_id": PROJECT,
        "parent_session_id": parent,
        "execution_mode": "one_shot",
        "sandbox_config": sandbox,
    });
    rig.pane
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     terminal_id, provider, prompt, status, resume_metadata_json)
             VALUES ($1, $2, $3, $4, $5, 'claude', 'synthetic task', 'running', $6)",
            &[&original, &LOCAL, &parent, &child, &old_terminal, &metadata],
        )
        .await;
    rig.pane
        .execute(
            "UPDATE terminals SET agent_run_id = $2 WHERE id = $1",
            &[&old_terminal, &original],
        )
        .await;
    rig.pane
        .execute(
            "UPDATE sessions SET agent_run_id = $2 WHERE id = $1",
            &[&child, &original],
        )
        .await;

    // The product's own writes park the run.
    record_provider_native_session(pool, original, LOCAL, child, "fixture-thread").await?;
    let exited = pool
        .transaction(None, async |tx| {
            gobby_terminals::repository::exit_run_terminal_in(tx, old_terminal, &[])
                .await
                .map_err(anyhow::Error::from)
        })
        .await?;
    assert!(exited);
    let sink: StatusSink = Arc::new(|_| {});
    assert_eq!(
        restart::reconcile(pool, LOCAL, &sink, Some(&[original]), &[]).await?,
        1
    );
    Ok((child, original, workspace))
}

fn relaunch_io(
    rig: &Rig,
    prompt: &std::path::Path,
    lose_reply: bool,
) -> Result<(Arc<RelaunchIo>, Arc<SpawnHost>)> {
    let host = &rig.published.as_ref().context("published host")?.host;
    let io = Arc::new(RelaunchIo {
        host: Arc::clone(host),
        pane: Arc::clone(&rig.pane),
        prompt: prompt.to_owned(),
        lose_reply,
        draft: AtomicBool::new(false),
        first_hook: StdMutex::default(),
        launched: StdMutex::default(),
        stopped: PromptStop::default(),
        revoked: StdMutex::default(),
    });
    let spawn = SpawnHost::new(
        Arc::clone(&rig.pane.pool),
        LOCAL,
        io.clone(),
        Duration::ZERO,
    )?
    .with_launch_attention(Some(Arc::clone(host)));
    Ok((io, Arc::new(spawn)))
}

/// The daemon stops after the process started and before it recorded that.
#[tokio::test]
async fn a_live_relaunch_whose_prompt_was_never_sent_is_stopped_and_not_handed_over() -> Result<()>
{
    never_sent(false).await
}

/// The stop lands after the first hook finished the hand-off and before the start was recorded.
#[tokio::test]
async fn a_handed_over_relaunch_whose_prompt_was_never_sent_is_stopped() -> Result<()> {
    never_sent(true).await
}

async fn never_sent(first_hook: bool) -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let pool = &rig.pane.pool;
    let (child, original, _workspace) = parked_run(&rig).await?;
    let file = private_prompt(MULTILINE)?;
    let (io, spawn) = relaunch_io(&rig, file.path(), true)?;
    if first_hook {
        *io.first_hook.lock().unwrap() = Some(original);
    }

    let outcome = spawn.relaunch(original).await;

    let launched = io.launched.lock().unwrap().clone();
    let [successor] = launched.as_slice() else {
        anyhow::bail!("expected one launch: {outcome:?}");
    };
    let run = successor.run_id;
    let terminal = successor.terminal_id.context("successor terminal")?;
    assert_eq!(outcome.ok(), Some(Relaunch::InDoubt { run }));

    assert_eq!(spawn.settle_relaunches().await?, 1);

    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT r.status, r.terminal_reason, t.state, t.attempt_generation,
                    s.agent_run_id = r.id, r.resume_metadata_json ? 'native_spawn_phase',
                    (SELECT count(*) FROM inter_session_messages
                     WHERE from_session = $2 AND message_type = 'agent_recovery')
             FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id
             JOIN sessions s ON s.id = r.child_session_id WHERE r.id = $1",
            &[&run, &child],
        )
        .await?;
    assert_eq!(
        *io.stopped.0.lock().unwrap(),
        [(run, terminal, row.get::<_, i32>(3))]
    );
    assert_eq!(row.get::<_, &str>(0), "cancelled");
    assert_eq!(row.get::<_, Option<&str>>(1), Some("daemon_stop"));
    assert_eq!(row.get::<_, &str>(2), "exited");
    assert_eq!(row.get::<_, Option<bool>>(4), Some(true));
    assert!(!row.get::<_, bool>(5));
    assert_eq!(row.get::<_, i64>(6), 0, "nothing was handed over");
    assert_eq!(io.launched.lock().unwrap().len(), 1);
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_relaunch_with_an_unconfirmed_prompt_stops_its_process_and_parks_again() -> Result<()> {
    unconfirmed(false).await
}

#[tokio::test]
async fn a_handed_over_relaunch_with_an_unconfirmed_prompt_parks_again() -> Result<()> {
    unconfirmed(true).await
}

async fn unconfirmed(first_hook: bool) -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let pool = &rig.pane.pool;
    let (child, original, _workspace) = parked_run(&rig).await?;
    let file = private_prompt(MULTILINE)?;
    let (io, spawn) = relaunch_io(&rig, file.path(), false)?;
    if first_hook {
        *io.first_hook.lock().unwrap() = Some(original);
    }
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);

    let outcome = spawn.relaunch(original).await;

    let launched = io.launched.lock().unwrap().clone();
    let [successor] = launched.as_slice() else {
        anyhow::bail!("expected one launch: {outcome:?}");
    };
    let run = successor.run_id;
    let terminal = successor.terminal_id.context("successor terminal")?;
    assert_eq!(
        outcome.ok(),
        Some(Relaunch::Refused {
            run: Some(run),
            error: "launch_prompt_submission_unconfirmed".to_owned(),
        })
    );
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT r.status, r.terminal_reason, t.state, t.attempt_generation,
                    s.agent_run_id = r.id, r.resume_metadata_json ? 'native_spawn_phase',
                    (r.resume_metadata_json ->> 'daemon_stop_resume_failure_count')::int,
                    o.resume_metadata_json ->> 'daemon_stop_resume_consumed_by_run_id',
                    (SELECT count(*) FROM inter_session_messages
                     WHERE from_session = $3 AND message_type = 'agent_recovery')
             FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id
             JOIN sessions s ON s.id = r.child_session_id JOIN agent_runs o ON o.id = $2
             WHERE r.id = $1",
            &[&run, &original, &child],
        )
        .await?;
    assert_eq!(row.get::<_, &str>(0), "cancelled");
    assert_eq!(row.get::<_, Option<&str>>(1), Some("daemon_stop"));
    assert_eq!(row.get::<_, &str>(2), "exited");
    assert_eq!(
        *io.stopped.0.lock().unwrap(),
        [(run, terminal, row.get::<_, i32>(3))]
    );
    assert_eq!(row.get::<_, Option<bool>>(4), Some(true));
    assert!(!row.get::<_, bool>(5));
    assert_eq!(row.get::<_, Option<i32>>(6), Some(1));
    assert_eq!(
        row.get::<_, Option<&str>>(7),
        Some(run.to_string().as_str())
    );
    assert_eq!(row.get::<_, i64>(8), 0);
    assert_eq!(*io.revoked.lock().unwrap(), [original, run]);
    assert_eq!(rig.pane.writes(), [(Kind::Paste, MULTILINE.to_owned())]);
    assert!(!file.path().try_exists()?);
    Ok(())
}

/// A prompt waits for the first hook of its process, which finishes the hand-off as well.
#[tokio::test]
async fn a_relaunch_handed_over_by_its_first_hook_still_gets_its_prompt() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let pool = &rig.pane.pool;
    let (child, original, _workspace) = parked_run(&rig).await?;
    let file = private_prompt(MULTILINE)?;
    let (io, spawn) = relaunch_io(&rig, file.path(), false)?;
    *io.first_hook.lock().unwrap() = Some(original);

    let relaunch = spawn.relaunch(original);
    tokio::pin!(relaunch);
    let outcome = tokio::select! {
        outcome = &mut relaunch => outcome,
        () = rig.pane.launch_entered.notified() => {
            let launch = io.launched.lock().unwrap()[0].clone();
            let mut submitted = event(HookEventType::BeforeAgent);
            submitted.source = SessionSource::Claude;
            submitted.data.insert("prompt".into(), json!(MULTILINE));
            rig.host().observe_launch_submit(
                launch.child_session_id,
                launch.project_id,
                &submitted,
                launch.run_id,
            );
            relaunch.await
        }
    };

    let launched = io.launched.lock().unwrap().clone();
    let [successor] = launched.as_slice() else {
        anyhow::bail!("expected one launch: {outcome:?}");
    };
    let run = successor.run_id;
    assert_eq!(outcome.ok(), Some(Relaunch::Started { run }));
    assert_eq!(
        rig.pane.writes(),
        [
            (Kind::Paste, MULTILINE.to_owned()),
            (Kind::Key, "enter".to_owned()),
        ]
    );
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT r.status, r.pid, r.resume_metadata_json ->> 'daemon_stop_resume_phase',
                    r.resume_metadata_json ? 'native_spawn_phase',
                    (SELECT count(*) FROM inter_session_messages
                     WHERE from_session = $2 AND message_type = 'agent_recovery')
             FROM agent_runs r WHERE r.id = $1",
            &[&run, &child],
        )
        .await?;
    assert_eq!(row.get::<_, &str>(0), "running");
    assert_eq!(row.get::<_, Option<i32>>(1), Some(4242));
    assert_eq!(row.get::<_, Option<&str>>(2), Some("finalized"));
    assert!(!row.get::<_, bool>(3));
    assert_eq!(row.get::<_, i64>(4), 1, "the parent is told once");
    assert!(io.stopped.0.lock().unwrap().is_empty());
    Ok(())
}

/// As at a fresh launch, a pane that holds an operator's draft keeps it: nothing is typed, the
/// process goes on without its prompt, and its session is handed over.
#[tokio::test]
async fn a_relaunch_leaves_an_operator_draft_untouched() -> Result<()> {
    const REASON: &str = "agent_running_without_launch_prompt_operator_draft";
    let (rig, _lease) = launch_rig().await?;
    let pool = &rig.pane.pool;
    let (child, original, _workspace) = parked_run(&rig).await?;
    let file = private_prompt(MULTILINE)?;
    let (io, spawn) = relaunch_io(&rig, file.path(), false)?;
    io.draft.store(true, Ordering::SeqCst);

    let outcome = spawn.relaunch(original).await;

    let launched = io.launched.lock().unwrap().clone();
    let [successor] = launched.as_slice() else {
        anyhow::bail!("expected one launch: {outcome:?}");
    };
    let run = successor.run_id;
    let terminal = successor.terminal_id.context("successor terminal")?;
    assert!(
        io.stopped.0.lock().unwrap().is_empty(),
        "the pane with the draft was stopped: {outcome:?}"
    );
    assert!(rig.pane.writes().is_empty());
    assert!(matches!(
        rig.ledger(terminal).await,
        ComposerRead::Draft { .. }
    ));
    assert_eq!(
        rig.pane.frame.lock().unwrap().as_deref(),
        Some("operator draft")
    );
    assert_eq!(outcome.ok(), Some(Relaunch::Started { run }));
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT r.status, t.state, s.agent_run_id = r.id,
                    r.resume_metadata_json ->> 'daemon_stop_resume_phase',
                    r.resume_metadata_json ? 'native_spawn_phase',
                    (SELECT count(*) FROM inter_session_messages
                     WHERE from_session = $2 AND to_session = r.parent_session_id
                       AND message_type = 'agent_launch_prompt_failed'
                       AND metadata_json ->> 'error_code' = $3)
             FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id
             JOIN sessions s ON s.id = r.child_session_id WHERE r.id = $1",
            &[&run, &child, &REASON],
        )
        .await?;
    assert_eq!(row.get::<_, &str>(0), "running");
    assert_eq!(row.get::<_, &str>(1), "live");
    assert_eq!(row.get::<_, Option<bool>>(2), Some(true));
    assert_eq!(row.get::<_, Option<&str>>(3), Some("finalized"));
    assert!(!row.get::<_, bool>(4), "the launch prompt is settled");
    assert_eq!(row.get::<_, i64>(5), 1, "the parent is told once");
    assert!(!file.path().try_exists()?, "the private prompt is removed");
    Ok(())
}

/// The daemon stops after the process started, and an operator types into the pane before the
/// next daemon settles the relaunch. As after a fresh launch, the pane and the draft stay.
#[tokio::test]
async fn a_stopped_relaunch_with_an_operator_draft_keeps_its_pane() -> Result<()> {
    const REASON: &str = "launch_prompt_recovered_before_paste";
    let (rig, _lease) = launch_rig().await?;
    let pool = &rig.pane.pool;
    let (child, original, _workspace) = parked_run(&rig).await?;
    let file = private_prompt(MULTILINE)?;
    let (io, spawn) = relaunch_io(&rig, file.path(), true)?;
    io.draft.store(true, Ordering::SeqCst);

    let outcome = spawn.relaunch(original).await;

    let launched = io.launched.lock().unwrap().clone();
    let [successor] = launched.as_slice() else {
        anyhow::bail!("expected one launch: {outcome:?}");
    };
    let run = successor.run_id;
    let terminal = successor.terminal_id.context("successor terminal")?;
    assert_eq!(outcome.ok(), Some(Relaunch::InDoubt { run }));

    assert_eq!(spawn.settle_relaunches().await?, 1);

    assert!(
        io.stopped.0.lock().unwrap().is_empty(),
        "the pane with the draft was stopped"
    );
    assert!(rig.pane.writes().is_empty(), "no prompt was typed");
    assert!(matches!(
        rig.ledger(terminal).await,
        ComposerRead::Draft { .. }
    ));
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT r.status, r.error, t.state,
                    r.resume_metadata_json ->> 'daemon_stop_resume_phase',
                    r.resume_metadata_json ? 'native_spawn_phase',
                    (SELECT count(*) FROM inter_session_messages
                     WHERE from_session = $2 AND to_session = r.parent_session_id
                       AND message_type = 'agent_launch_prompt_failed'
                       AND metadata_json ->> 'error_code' = $3)
             FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id WHERE r.id = $1",
            &[&run, &child, &REASON],
        )
        .await?;
    assert_eq!(row.get::<_, &str>(0), "error");
    assert_eq!(row.get::<_, Option<&str>>(1), Some(REASON));
    assert_eq!(row.get::<_, &str>(2), "live");
    assert_eq!(row.get::<_, Option<&str>>(3), Some("finalized"));
    assert!(!row.get::<_, bool>(4), "the launch prompt is settled");
    assert_eq!(row.get::<_, i64>(5), 1, "the parent is told once");

    assert_eq!(spawn.settle_relaunches().await?, 0);
    assert_eq!(
        io.launched.lock().unwrap().len(),
        1,
        "nothing is relaunched"
    );
    Ok(())
}

#[tokio::test]
async fn launch_prompt_declines_an_operator_draft_without_waiting_or_typing() -> Result<()> {
    const REASON: &str = "agent_running_without_launch_prompt_operator_draft";
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 760).await?;
    let terminal = launch.terminal_id.context("bound terminal")?;
    let file = private_prompt(MULTILINE)?;
    rig.pane.fire(Interrupt::Draft(terminal)).await;
    assert!(matches!(
        rig.ledger(terminal).await,
        ComposerRead::Draft { .. }
    ));

    let outcome = tokio::time::timeout(
        DRAFT_CHECK_LIMIT,
        submit(&rig, &launch, Some(&launch), file.path()),
    )
    .await
    .context("launch must return without waiting for the operator to clear the draft")??;

    assert_eq!(outcome, LaunchPromptOutcome::NotReady);
    assert!(rig.pane.writes().is_empty());
    assert!(matches!(
        rig.ledger(terminal).await,
        ComposerRead::Draft { .. }
    ));
    assert_eq!(
        rig.pane.frame.lock().unwrap().as_deref(),
        Some("operator draft")
    );
    assert!(!file.path().try_exists()?);
    let db = rig.pane.pool.get().await?;
    let row = db
        .query_one(
            "SELECT r.status, r.error, r.resume_metadata_json ->> 'native_spawn_phase',
        t.state, t.unresolved_writes FROM agent_runs r JOIN terminals t ON t.id = r.terminal_id
        WHERE r.id = $1",
            &[&launch.run_id],
        )
        .await?;
    assert_eq!(row.get::<_, String>(0), "running");
    assert_eq!(row.get::<_, String>(1), REASON);
    assert!(row.get::<_, Option<String>>(2).is_none());
    assert_eq!(row.get::<_, String>(3), "live");
    assert_eq!(row.get::<_, Value>(4), json!({}));
    let row = db
        .query_one(
            "SELECT
        (SELECT count(*) FROM inter_session_messages WHERE from_session = $1 AND to_session = $2
           AND metadata_json ->> 'error_code' = $3),
        (SELECT count(*) FROM attention_states WHERE entry_id = $4 AND reason = $3)",
            &[
                &launch.child_session_id,
                &launch.parent_session_id,
                &REASON,
                &format!(
                    "launch-prompt:{}:{}",
                    launch.child_session_id, launch.run_id
                ),
            ],
        )
        .await?;
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (1, 1));
    drop(db);
    assert_eq!(rig.dispatch(launch.child_session_id).await?, delivered());
    let mut expected = blind_wipe_keys();
    expected.extend(wake_typed());
    assert_eq!(rig.pane.writes(), expected);
    assert!(rig.pane.frame.lock().unwrap().is_none());
    assert_eq!(rig.ledger(terminal).await, ComposerRead::Empty);
    Ok(())
}

#[tokio::test]
async fn launch_prompt_payload_cannot_end_the_bracketed_paste() -> Result<()> {
    let (rig, _lease) = launch_rig().await?;
    let launch = target(&rig, 740).await?;
    let file = private_prompt("first line\x1b[201~\nsecond line\x03")?;

    assert_eq!(
        submit(&rig, &launch, Some(&launch), file.path()).await?,
        LaunchPromptOutcome::Submitted
    );

    let writes = rig.pane.writes();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].0, Kind::Paste);
    assert!(writes[0].1.contains("first line"));
    assert!(writes[0].1.contains("\nsecond line"));
    assert!(!writes[0].1.contains('\x1b'));
    assert!(!writes[0].1.contains('\x03'));
    assert_eq!(writes[1], (Kind::Key, "enter".to_owned()));
    Ok(())
}
