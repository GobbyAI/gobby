use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::node_commands::{
    CONTRACT_VERSION, CancelSignal, CommandFrame, ErrReply, ErrorBody, ExitReason, FalseFlag,
    OkReply, ReplyFrame, ReplyResult, ReplyTag, ReportAgent, ReportBody, ReportExit,
    StopExactResult, StopExactStatus, TrueFlag,
};
use gobby_daemon::nodes::HubNodes;
use gobby_daemon::nodes::remote_release::{self, ReleaseServices};
use gobby_daemon::nodes::report_inbox::NodeReportInbox;
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeContext};
use gobby_daemon::periodic::{NativeOutcome, NativeStep, NativeStop};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    CHILD, CleanExitOwners, DEPLOYMENT, Fixture, HOST_EPOCH, HUB, NODE, OWNER, PROJECT, RUN,
    SpawnRows, TERM, agent, assert_untouched_sibling, exit, remote_stop_marker, spawn_failure,
    spawn_fixture,
};

const JOB: &str = "remote-run-reconcile";
const REPORTED_PID: i32 = 4321;

fn construct(
    fixture: &Fixture,
    inbox: &Arc<NodeReportInbox>,
) -> Result<(Arc<dyn NativeStep>, tempfile::TempDir)> {
    construct_on(fixture, inbox, hub_nodes(fixture))
}

fn hub_nodes(fixture: &Fixture) -> Arc<HubNodes> {
    Arc::new(HubNodes {
        db: Arc::clone(&fixture.pool),
        registry: Default::default(),
        timing: Default::default(),
    })
}

fn construct_on(
    fixture: &Fixture,
    inbox: &Arc<NodeReportInbox>,
    nodes: Arc<HubNodes>,
) -> Result<(Arc<dyn NativeStep>, tempfile::TempDir)> {
    let entry = NATIVE_STEPS
        .iter()
        .find(|entry| entry.step == JOB)
        .context("the remote reconcile job is registered")?;
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), HUB.to_string())?;
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert_shared(Arc::clone(inbox));
    extensions.insert_shared(nodes);
    let completion: Arc<dyn CompletionDelivery> = Arc::new(CleanExitOwners::default());
    extensions.insert(completion);
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&fixture.pool)),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let step = (entry.construct)(&NativeContext {
        database_url: fixture.database.url(),
        home: home.path(),
        fence: Some(&WriteFence::new(DEPLOYMENT, 1)),
        family: Some(&family),
        native_families: None,
        clock: None,
    })?;
    Ok((step, home))
}

async fn submit(
    inbox: &NodeReportInbox,
    revision: u64,
    agents: Vec<ReportAgent>,
    exits: Vec<ReportExit>,
) -> Result<()> {
    let result = inbox
        .submit(
            &NODE.to_string(),
            ReportBody {
                v: CONTRACT_VERSION,
                hub_epoch: Some(inbox.hub_epoch()),
                revision,
                host_epoch: HOST_EPOCH,
                accepted: Vec::new(),
                agents,
                exits,
            },
            65_536,
            async |_, _| Ok::<_, std::convert::Infallible>(()),
            async |_, _| Ok(()),
        )
        .await;
    ensure!(result.is_ok(), "report {revision} was refused: {result:?}");
    Ok(())
}

async fn run(job: &dyn NativeStep) -> NativeOutcome {
    let (_stop, running) = watch::channel(false);
    job.run(NativeStop(running)).await
}

fn report_agent() -> ReportAgent {
    agent(
        &RUN.to_string(),
        &TERM.to_string(),
        REPORTED_PID.unsigned_abs().into(),
    )
}

#[tokio::test]
async fn job_records_spawn_identity_and_preserves_it_on_repeat_observation() -> Result<()> {
    let Some(fixture) = spawn_fixture("pending", "{}", "pending").await? else {
        return Ok(());
    };
    let inbox = Arc::new(NodeReportInbox::new());
    let before = fixture.spawn_rows().await?;
    assert_eq!((before.pid, before.run_terminal), (None, None));
    let (job, _home) = construct(&fixture, &inbox)?;

    // Python recording spawn-confirmed, both revisions. Recording an identity is
    // not run settlement and a repeated live observation keeps the same binding.
    for revision in [1, 2] {
        submit(&inbox, revision, vec![report_agent()], Vec::new()).await?;
        let outcome = run(&*job).await;
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.count, Some(0));
        let observed = fixture.spawn_rows().await?;
        assert_eq!(observed.pid, Some(REPORTED_PID));
        assert_eq!(observed.run_terminal, Some(TERM));
        assert_eq!(observed.terminal_state, "live");
        assert_eq!(observed.host_epoch, Some(HOST_EPOCH.to_string()));
        assert_eq!(observed.run_status, "pending");
        assert!(inbox.take().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn lost_lease_refuses_a_queued_report_without_consuming_it() -> Result<()> {
    let Some(fixture) = spawn_fixture("pending", "{}", "pending").await? else {
        return Ok(());
    };
    let inbox = Arc::new(NodeReportInbox::new());
    let (job, _home) = construct(&fixture, &inbox)?;
    submit(&inbox, 1, vec![report_agent()], Vec::new()).await?;
    let before = fixture.spawn_rows().await?;

    fixture.pool.revoke_fence();
    let outcome = run(&*job).await;

    assert!(!outcome.ok);
    assert_eq!(outcome.count, None);
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("stale deployment authority")),
        "{outcome:?}"
    );
    assert_eq!(fixture.spawn_rows().await?, before);
    let reports = inbox.take();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, NODE.to_string());
    assert_eq!(reports[0].1.snapshot.revision, 1);
    Ok(())
}

#[tokio::test]
async fn job_settles_spawn_failure_once() -> Result<()> {
    let Some(fixture) = spawn_fixture("pending", "{}", "pending").await? else {
        return Ok(());
    };
    let inbox = Arc::new(NodeReportInbox::new());
    let (job, _home) = construct(&fixture, &inbox)?;

    submit(&inbox, 1, Vec::new(), vec![exit(RUN, TERM, false)]).await?;
    let settled = run(&*job).await;
    assert!(settled.ok, "{settled:?}");
    assert_eq!(settled.count, Some(1));
    let ended = fixture.rows().await?;
    assert_eq!(ended.terminal_state, "exited");
    assert_eq!(ended.run_status, "error");
    assert_eq!(ended.run_error.as_deref(), Some(spawn_failure().as_str()));
    assert_untouched_sibling(&ended);

    submit(&inbox, 2, Vec::new(), Vec::new()).await?;
    let repeated = run(&*job).await;
    assert!(repeated.ok, "{repeated:?}");
    assert_eq!(repeated.count, Some(0));
    assert_eq!(fixture.rows().await?, ended);
    Ok(())
}

async fn observe_absence(
    first_exits: Vec<ReportExit>,
    terminal_state: &str,
) -> Result<Option<serde_json::Value>> {
    let Some(fixture) = Fixture::new("running", "{}", terminal_state).await? else {
        return Ok(None);
    };
    fixture
        .setup(&format!(
            "UPDATE terminals SET host_epoch = '{HOST_EPOCH}' WHERE id = '{TERM}'"
        ))
        .await?;
    let inbox = Arc::new(NodeReportInbox::new());
    let (job, _home) = construct(&fixture, &inbox)?;
    let before = fixture.rows().await?;

    submit(&inbox, 1, Vec::new(), first_exits).await?;
    let first = run(&*job).await;
    assert!(first.ok, "{first:?}");
    assert_eq!(first.count, Some(0));
    assert_eq!(fixture.rows().await?, before);
    assert!(remote_stop_marker(&fixture).await?.is_none());

    submit(&inbox, 2, Vec::new(), Vec::new()).await?;
    let repeat = run(&*job).await;
    assert!(repeat.ok, "{repeat:?}");
    assert_eq!(repeat.count, Some(0));
    assert_eq!(fixture.rows().await?, before);
    let hold = remote_stop_marker(&fixture)
        .await?
        .context("an absent terminal without exact stop proof leaves the workspace held")?;
    assert_eq!(hold["terminal_stop_pending"], true);
    Ok(Some(hold))
}

#[tokio::test]
async fn job_holds_a_live_terminal_after_two_absent_reports() -> Result<()> {
    if let Some(hold) = observe_absence(Vec::new(), "live").await? {
        assert_eq!(hold["workspace_held"], true);
    }
    Ok(())
}

#[tokio::test]
async fn job_treats_launched_exit_as_absence_without_stop_proof() -> Result<()> {
    let launched = ReportExit {
        reason: ExitReason::Exited,
        exit_code: Some(1),
        ..exit(RUN, TERM, true)
    };
    if let Some(hold) = observe_absence(vec![launched], "live").await? {
        assert_eq!(hold["workspace_held"], true);
    }
    Ok(())
}

#[tokio::test]
async fn job_holds_an_exited_terminal_without_process_group_proof() -> Result<()> {
    if let Some(hold) = observe_absence(Vec::new(), "exited").await? {
        assert_eq!(hold["workspace_held"], true);
    }
    Ok(())
}

#[tokio::test]
async fn job_leaves_recovery_protected_runs_untouched() -> Result<()> {
    let Some(fixture) =
        Fixture::new("running", r#"{"reconciliation_pending":true}"#, "live").await?
    else {
        return Ok(());
    };
    let inbox = Arc::new(NodeReportInbox::new());
    let (job, _home) = construct(&fixture, &inbox)?;
    let before = fixture.rows().await?;

    for revision in [1, 2] {
        submit(&inbox, revision, Vec::new(), Vec::new()).await?;
        let outcome = run(&*job).await;
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.count, Some(0));
        assert_eq!(fixture.rows().await?, before);
        assert!(remote_stop_marker(&fixture).await?.is_none());
    }
    Ok(())
}

enum FenceReply {
    Exact(StopExactStatus, Option<u64>),
    Error(&'static str),
}

impl FenceReply {
    fn frame(self, request_id: String) -> ReplyFrame {
        match self {
            Self::Exact(status, observed_epoch) => ReplyFrame::Ok(OkReply {
                frame_type: ReplyTag,
                v: CONTRACT_VERSION,
                request_id,
                ok: TrueFlag,
                result: ReplyResult::StopExact(StopExactResult {
                    status,
                    observed_host_epoch: observed_epoch.map(|epoch| epoch.to_string()),
                }),
            }),
            Self::Error(code) => ReplyFrame::Err(ErrReply {
                frame_type: ReplyTag,
                v: CONTRACT_VERSION,
                request_id,
                ok: FalseFlag,
                error: ErrorBody {
                    code: code.into(),
                    message: "synthetic node reply".into(),
                    stage: None,
                },
            }),
        }
    }
}

async fn observe_in_doubt(reply: FenceReply) -> Result<Option<(Fixture, SpawnRows)>> {
    let Some(fixture) = spawn_fixture("pending", "{}", "pending").await? else {
        return Ok(None);
    };
    fixture
        .setup(&format!(
            "UPDATE terminals SET attempt_started_at = now() - interval '2 days' WHERE id = '{TERM}';
             UPDATE agent_runs SET terminal_id = '{TERM}' WHERE id = '{RUN}'"
        ))
        .await?;
    let inbox = Arc::new(NodeReportInbox::new());
    let nodes = hub_nodes(&fixture);
    let (connection, _close, mut commands) = nodes.registry.register(NODE);
    assert!(nodes.registry.mark_live(NODE, connection));
    let (job, _home) = construct_on(&fixture, &inbox, Arc::clone(&nodes))?;
    let before = fixture.spawn_rows().await?;
    assert_eq!(before.host_epoch, None, "the attempt has no original epoch");

    submit(&inbox, 1, Vec::new(), Vec::new()).await?;
    let first = tokio::select! {
        outcome = run(&*job) => outcome,
        command = commands.recv() => anyhow::bail!("first absence sent a command: {command:?}"),
    };
    assert!(first.ok, "{first:?}");
    assert_eq!(first.count, Some(0));
    assert_eq!(fixture.spawn_rows().await?, before);
    assert!(remote_stop_marker(&fixture).await?.is_none());

    submit(&inbox, 2, Vec::new(), Vec::new()).await?;
    let answer = async {
        let command = tokio::time::timeout(Duration::from_secs(2), commands.recv())
            .await?
            .context("the in-doubt follow-up reached the node channel")?;
        let CommandFrame::StopExact(command) = command else {
            anyhow::bail!("the in-doubt follow-up must use the exact-stop command");
        };
        assert_eq!(command.payload.run_id, RUN.to_string());
        assert_eq!(command.payload.terminal_id, TERM.to_string());
        assert_eq!(command.payload.signal, CancelSignal::Kill);
        assert_eq!(command.payload.expected_host_epoch, None);
        commands.resolve(reply.frame(command.request_id));
        Ok::<_, anyhow::Error>(())
    };
    let (outcome, ()) =
        tokio::try_join!(async { Ok::<_, anyhow::Error>(run(&*job).await) }, answer)?;
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.count, Some(0));
    let observed = fixture.spawn_rows().await?;
    assert_eq!(observed, before);
    let held = remote_stop_marker(&fixture)
        .await?
        .context("the in-doubt attempt has an exact remote stop hold")?;
    assert_eq!(held["machine_id"], NODE.to_string());
    assert_eq!(held["run_id"], RUN.to_string());
    assert_eq!(held["terminal_id"], TERM.to_string());
    assert_eq!(
        held["attempt_generation"],
        fixture.attempt_generation().await?
    );
    assert_eq!(held.get("expected_host_epoch"), Some(&Value::Null));
    assert_eq!(held["workspace_held"], true);
    assert_eq!(held["terminal_stop_pending"], true);
    Ok(Some((fixture, observed)))
}

#[tokio::test]
async fn job_refuses_stopped_reply_without_an_original_epoch() -> Result<()> {
    if let Some((_, observed)) =
        observe_in_doubt(FenceReply::Exact(StopExactStatus::Stopped, None)).await?
    {
        assert_eq!(
            (observed.terminal_state.as_str(), observed.host_epoch),
            ("pending", None)
        );
    }
    Ok(())
}

#[tokio::test]
async fn job_refuses_an_in_doubt_not_found_reply() -> Result<()> {
    if let Some((_, observed)) = observe_in_doubt(FenceReply::Error("not_found")).await? {
        assert_eq!(observed.terminal_state, "pending");
    }
    Ok(())
}

#[tokio::test]
async fn job_refuses_an_unproven_stop_reply() -> Result<()> {
    if let Some((_, observed)) = observe_in_doubt(FenceReply::Exact(
        StopExactStatus::Unproven,
        Some(HOST_EPOCH),
    ))
    .await?
    {
        assert_eq!(observed.terminal_state, "pending");
    }
    Ok(())
}

#[tokio::test]
async fn job_refuses_an_in_doubt_timeout_reply() -> Result<()> {
    if let Some((_, observed)) = observe_in_doubt(FenceReply::Error("node_timeout")).await? {
        assert_eq!(observed.terminal_state, "pending");
    }
    Ok(())
}

#[tokio::test]
async fn operator_settles_a_held_attempt_without_an_original_epoch() -> Result<()> {
    let Some((fixture, pending)) = observe_in_doubt(FenceReply::Exact(
        StopExactStatus::Stopped,
        Some(HOST_EPOCH),
    ))
    .await?
    else {
        return Ok(());
    };
    let held = remote_stop_marker(&fixture).await?;
    let nodes = hub_nodes(&fixture);
    let services = ReleaseServices {
        pool: &fixture.pool,
        nodes: &nodes,
        sessions: Arc::new(|_| {}),
    };
    let body = json!({
        "run_id": RUN,
        "machine_id": NODE,
        "terminal_id": TERM,
        "attempt_generation": fixture.attempt_generation().await?,
        "expected_host_epoch": null,
        "reason": "the original machine was retired",
    });
    let request = |caller| {
        Request::post("/api/nodes/runs/release")
            .extension(Admission::Admitted(caller))
            .body(Body::from(body.to_string()))
    };
    for caller in [
        Caller::ApiKey {
            user_id: OWNER.to_string(),
            machine_id: NODE.to_string(),
            key_id: "node".into(),
        },
        Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: CHILD.to_string(),
            project_id: PROJECT.to_string(),
            machine_id: NODE.to_string(),
            agent_run_id: Some(RUN.to_string()),
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        }),
    ] {
        let response =
            remote_release::serve(request(caller)?, &HUB.to_string(), Some(&services)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(fixture.spawn_rows().await?, pending);
        assert_eq!(remote_stop_marker(&fixture).await?, held);
    }

    let operator = Caller::Browser {
        user_id: OWNER.to_string(),
    };
    let response =
        remote_release::serve(request(operator)?, &HUB.to_string(), Some(&services)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fixture.spawn_rows().await?,
        SpawnRows {
            run_status: "error".into(),
            ..pending
        }
    );
    let kept = remote_stop_marker(&fixture)
        .await?
        .context("the operator leaves the exact stop pending")?;
    assert_eq!(kept.get("expected_host_epoch"), Some(&Value::Null));
    assert_eq!(kept["terminal_stop_pending"], true);
    assert_eq!(kept["released"]["by"], OWNER.to_string());
    assert_eq!(kept["released"]["reason"], body["reason"]);
    Ok(())
}
