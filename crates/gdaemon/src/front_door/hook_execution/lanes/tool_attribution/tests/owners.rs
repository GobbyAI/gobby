//! The lane's owners for one delivery, as `Lanes::build` binds them: normalization, skill
//! metadata, handoff scheduling and the shell receipt owner.

use std::{
    io::{BufRead as _, BufReader},
    process::{Child, Command, Stdio},
    sync::Mutex,
};

use gobby_agents::{attention::AttentionStore, messaging::wake::LiveWakeDispatcher};
use gobby_core::{
    family::{ConfigEpoch, config_channel},
    hook_ledger::EpochScope,
    process_identity::process_birth_identity,
    route_family::BoxFut,
};
use gobby_ingress::{
    handlers::skill_interceptor::SkillMetadataSource, sessions::coordinator::SessionCoordinator,
};
use gobby_sessions::{
    StatusWorker, activity_pulse::ActivityPulse, transcript_service::TranscriptHost,
};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::Map;

use super::*;
use crate::front_door::hook_execution::lanes::{LaneHandles, LaneOverrides, Lanes, WorkerHandoff};
use crate::hook_handlers::{
    composer::provider_recovery::{RecoveryJobs, WakeBinding},
    shell_receipts::ShellReceiptOwner,
    test_support::logged,
};
use crate::hook_skill_metadata::HubSkillMetadata;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

mod claim_fence;
#[cfg(unix)]
mod formatter;

const CALL: &str = "call-1";
const PATCH: &str =
    "diff --git a/note.txt b/note.txt\n--- a/note.txt\n+++ b/note.txt\n@@ -1 +1 @@\n-old\n+new\n";
const REWRITE: &str = "_validated_apply_command";

const LOCAL: HookMutationScope = HookMutationScope {
    machine_id: MACHINE,
    project_id: PROJECT,
};
const REMOTE: HookMutationScope = HookMutationScope {
    machine_id: FAR_MACHINE,
    project_id: PROJECT,
};

/// The lanes of a hub whose own machine is `MACHINE`.
fn lanes(fixture: &Fixture, overrides: Option<Arc<dyn LaneOverrides>>) -> Lanes {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Lanes::build(
        LaneHandles {
            comms_mirror_read: None,
            attached_speech: None,
            pool: Arc::clone(&fixture.pool),
            home: fixture.root.clone(),
            user_home: fixture.root.clone(),
            hub: MACHINE,
            config,
            publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
            worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
            activity: Arc::new(ActivityPulse::default()),
            transcripts: Arc::new(TranscriptHost::new(
                Arc::clone(&fixture.pool),
                fixture.root.clone(),
            )),
            stop: StopControl::new().0,
            attention: Arc::new(AttentionStore::new(
                Arc::clone(&fixture.pool),
                || (chrono::Utc::now(), std::time::Instant::now()),
                |_| Box::pin(async {}),
            )),
            tools: Arc::new(NativeToolsSlot::default()),
            status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
            wake: Arc::new(LiveWakeDispatcher::default()),
            recovery: Arc::new(RecoveryJobs::new()),
            drain: None,
            coordinator: Arc::new(SessionCoordinator::default()),
            hold_open_interactions: None,
            broker: BroadcastBroker::default(),
        },
        overrides,
    )
}

fn receipts(lanes: &Lanes, scope: HookMutationScope) -> ShellReceiptOwner<LaneShellLedger> {
    lanes.tool_attribution(scope).receipts
}

/// A hook in the fixture checkout, 150 seconds after the epoch.
fn event(fixture: &Fixture, source: SessionSource, data: Value) -> anyhow::Result<HookEvent> {
    let root = fixture.root()?;
    let mut data = data.as_object().cloned().context("event data")?;
    data.insert("cwd".into(), json!(root));
    data.insert("verification_execution_id".into(), json!(CALL));
    Ok(HookEvent {
        event_type: HookEventType::AfterTool,
        session_id: "attribution-owner".into(),
        source,
        timestamp: time::OffsetDateTime::from_unix_timestamp(150)?,
        data,
        machine_id: Some(MACHINE.to_string()),
        cwd: Some(root.to_owned()),
        user_id: None,
        project_id: Some(PROJECT.to_string()),
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    })
}

fn bash(command: &str) -> Value {
    json!({"tool_name": "Bash", "tool_input": {"command": command}})
}

/// Makes the fixture root a Git checkout registered on `machine`.
async fn register(fixture: &Fixture, machine: Uuid) -> anyhow::Result<()> {
    let output = Command::new("git")
        .current_dir(&fixture.root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["init", "--quiet", "--initial-branch=main"])
        .output()?;
    anyhow::ensure!(output.status.success(), "git init failed");
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&machine, &PROJECT, &fixture.root()?],
        )
        .await?;
    Ok(())
}

/// The variables of a session whose shell call started under `TASK`.
fn bound_call(root: &str) -> Value {
    let task = TASK.to_string();
    json!({
        "claimed_tasks": {(&task): "#1"},
        "task_selection_history": [{"epoch": "1970-01-01T00:01:40.000000", "task_id": task}],
        "task_tool_bindings": {
            (format!("claude:{CALL}")): {"started_at": 120.0, "checkout_tasks": "map"},
        },
        "task_tool_checkout_maps": {"map": {(root): task}},
    })
}

#[tokio::test]
async fn a_local_shell_event_is_normalized_with_the_hub_checkout() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    register(&fixture, MACHINE).await?;
    fixture.write("change.patch", PATCH)?;
    let lanes = lanes(&fixture, None);
    let services = lanes.tool_attribution(LOCAL).services;

    // Only a provider that runs rewritten input gets the validated patch embedded.
    for (source, rewritten) in [(SessionSource::Claude, true), (SessionSource::Codex, false)] {
        let mut event = event(
            &fixture,
            source,
            json!({"toolName": "shell", "toolArgs": {"command": "git apply change.patch"}}),
        )?;
        services
            .normalize(EpochScope::Local, &mut event)
            .await
            .expect("a hub event normalizes");

        assert_eq!(event.data.get("tool_name"), Some(&json!("Bash")));
        assert_eq!(
            event.data.get("tool_input").map(|input| &input["command"]),
            Some(&json!("git apply change.patch"))
        );
        let rewrite = event.data.get(REWRITE).and_then(Value::as_str);
        assert_eq!(
            rewrite.is_some_and(|text| text.contains(PATCH)),
            rewritten,
            "{source:?}: {rewrite:?}"
        );
    }
    Ok(())
}

/// The node checkout transport is unbound, so a command that needs a checkout read fails for
/// another machine. The hub holds a checkout and a patch at the same path, which would answer
/// if the lane read the hub's disk.
#[tokio::test]
async fn a_remote_shell_event_never_reads_the_hub() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    register(&fixture, MACHINE).await?;
    fixture.write("change.patch", PATCH)?;
    let lanes = lanes(&fixture, None);
    let services = lanes.tool_attribution(REMOTE).services;
    let remote = EpochScope::Remote(FAR_MACHINE);

    // The patch of another machine is left unread: a write of unknown scope, never rewritten.
    let mut apply = event(
        &fixture,
        SessionSource::Claude,
        bash("git apply change.patch"),
    )?;
    services
        .normalize(remote, &mut apply)
        .await
        .expect("an unread patch normalizes");
    assert_eq!(apply.data.get("canonical_tool_kind"), Some(&json!("write")));
    assert_eq!(
        apply.data.get("canonical_repo_mutation"),
        Some(&json!(true))
    );
    assert!(!apply.data.contains_key(REWRITE));
    assert!(!apply.data.contains_key("canonical_read_file_paths"));

    // A merge names the checkout root it changes, which only the other machine can answer.
    let mut merge = event(&fixture, SessionSource::Claude, bash("git merge topic"))?;
    let refused = services.normalize(remote, &mut merge).await;
    assert!(refused.is_err(), "the hub answered: {:?}", merge.data);

    // An event that needs no checkout read still normalizes.
    let mut lookup = event(
        &fixture,
        SessionSource::Claude,
        json!({"function_name": "sample_lookup", "parameters": {"query": "sample"}}),
    )?;
    services
        .normalize(remote, &mut lookup)
        .await
        .expect("an event without checkout reads normalizes");
    assert_eq!(lookup.data.get("tool_name"), Some(&json!("sample_lookup")));
    Ok(())
}

#[tokio::test]
async fn a_failed_normalization_logs_its_reason_once_without_the_input() -> anyhow::Result<()> {
    const SECRET: &str = "private-fixture-text";
    let fixture = Fixture::new().await?;
    register(&fixture, MACHINE).await?;
    let lanes = lanes(&fixture, None);
    let services = lanes.tool_attribution(REMOTE).services;
    // A runtime that shut down cancels the blocking task before it starts.
    let gone = tokio::runtime::Runtime::new()?;
    let stopped = gone.handle().clone();
    gone.shutdown_background();

    for (stop, reason) in [
        (false, "checkout read failed"),
        (true, "blocking task lost"),
    ] {
        let mut merge = event(
            &fixture,
            SessionSource::Claude,
            bash(&format!("git merge {SECRET}")),
        )?;
        merge
            .metadata
            .insert("_platform_session_id".into(), json!(OWNER));
        let entered = stop.then(|| stopped.enter());
        let (answer, lines) =
            logged(services.normalize(EpochScope::Remote(FAR_MACHINE), &mut merge)).await;
        drop(entered);

        assert!(answer.is_err(), "{reason}: {:?}", merge.data);
        assert_eq!(lines.len(), 1, "{reason}: {lines:?}");
        for part in [
            "WARN",
            &format!("session_id={OWNER}"),
            &format!("reason={reason}"),
        ] {
            assert!(lines[0].contains(part), "{part}: {lines:?}");
        }
        assert!(!lines[0].contains(SECRET), "{reason}: {lines:?}");
    }
    Ok(())
}

async fn installed(
    source: &dyn SkillMetadataSource,
    project: Option<Uuid>,
) -> Vec<(String, String, bool, Option<Value>)> {
    source
        .installed(project, true)
        .await
        .expect("installed skills")
        .into_iter()
        .map(|skill| {
            (
                skill.name,
                skill.description,
                skill.internal,
                skill.metadata,
            )
        })
        .collect()
}

async fn excluded(source: &dyn SkillMetadataSource, session: Uuid) -> Vec<String> {
    source
        .exclusions(session, Some(PROJECT))
        .await
        .expect("skill exclusions")
}

#[tokio::test]
async fn skills_answer_as_the_hub_skill_metadata_does() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let definition = json!({
        "name": "sample-agent",
        "prompts": {"agent": "Sample prompt."},
        "workflows": {"rule_selectors": {}, "skill_selectors": {"exclude": ["sample-a"]}},
    });
    fixture
        .pool
        .get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO skills
                 (id, project_id, name, description, content, source_type, enabled, metadata)
             VALUES
                 (gen_random_uuid(), NULL, 'sample-a', 'global a', 'body', 'local', true, '{{}}'),
                 (gen_random_uuid(), '{PROJECT}', 'sample-b', 'project b', 'body', 'local', true,
                     '{{\"gobby\": {{\"internal\": true}}}}');
             INSERT INTO agent_definitions (id, project_id, name, definition_json) VALUES
                 (gen_random_uuid(), NULL, 'sample-agent', '{definition}');"
        ))
        .await?;
    fixture
        .seed(OWNER, &json!({"_agent_type": "sample-agent"}))
        .await?;
    let hub = HubSkillMetadata::new(Arc::clone(&fixture.pool));
    let lanes = lanes(&fixture, None);
    let skills = lanes.tool_attribution(LOCAL).skills;

    for (project, expected) in [
        (Some(PROJECT), vec!["sample-a", "sample-b"]),
        (None, vec!["sample-a"]),
    ] {
        let actual = installed(skills, project).await;
        assert_eq!(
            actual.iter().map(|skill| &skill.0).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(actual, installed(&hub, project).await);
    }
    for (session, expected) in [(OWNER, vec!["sample-a"]), (PEER, vec![])] {
        let actual = excluded(skills, session).await;
        assert_eq!(actual, expected);
        assert_eq!(actual, excluded(&hub, session).await);
    }
    Ok(())
}

/// Records each staged handoff: its entry, session and tool call.
#[derive(Default)]
struct Handoffs(Mutex<Vec<(&'static str, Uuid, Option<Value>)>>);

impl Handoffs {
    fn record<'a>(
        &'a self,
        entry: &'static str,
        binding: WakeBinding<'a>,
        event: Option<&'a HookEvent>,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let call = event.and_then(|event| event.data.get("verification_execution_id").cloned());
            self.0
                .lock()
                .expect("handoff log")
                .push((entry, binding.session, call));
        })
    }
}

impl WorkerHandoff for Handoffs {
    fn after_tool<'a>(&'a self, binding: WakeBinding<'a>, event: &'a HookEvent) -> BoxFut<'a, ()> {
        self.record("after_tool", binding, Some(event))
    }

    fn stop<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        self.record("stop", binding, None)
    }

    fn compact_boundary<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        self.record("compact_boundary", binding, None)
    }

    fn codex_compact_watch<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()> {
        self.record("codex_compact_watch", binding, None)
    }
}

struct HandoffOverride(Arc<Handoffs>);

impl LaneOverrides for HandoffOverride {
    fn worker_handoff(&self) -> Option<Arc<dyn WorkerHandoff>> {
        Some(Arc::<Handoffs>::clone(&self.0))
    }
}

#[tokio::test]
async fn a_scheduled_handoff_reaches_the_worker_once_after_the_tool() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    let handoffs = Arc::new(Handoffs::default());
    let lanes = lanes(
        &fixture,
        Some(Arc::new(HandoffOverride(Arc::clone(&handoffs)))),
    );
    let event = event(&fixture, SessionSource::Claude, bash("true"))?;

    lanes
        .tool_attribution(LOCAL)
        .services
        .schedule_handoff(
            WakeBinding {
                session: OWNER,
                scope: LOCAL,
                source: "claude",
                external_id: "attribution-owner",
            },
            &event,
        )
        .await
        .expect("scheduling never fails the hook");

    assert_eq!(
        *handoffs.0.lock().expect("handoff log"),
        [("after_tool", OWNER, Some(json!(CALL)))]
    );
    Ok(())
}

#[tokio::test]
async fn a_settled_shell_call_attributes_its_edits_to_the_bound_task() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    register(&fixture, MACHINE).await?;
    let root = fixture.root()?;
    let task = TASK.to_string();
    fixture.seed(OWNER, &bound_call(root)).await?;
    fixture
        .seed(
            PEER,
            &json!({
                "session_dirty_files": ["held.rs"],
                "session_dirty_file_checkouts": {(root): ["held.rs"]},
            }),
        )
        .await?;
    let lanes = lanes(&fixture, None);
    let receipts = receipts(&lanes, LOCAL);
    let event = event(&fixture, SessionSource::Claude, bash("make files"))?;

    receipts.begin(&event, &OWNER).await?;
    let begun = fixture.variables(OWNER).await?;
    let call = &begun["worktree_shell_calls"][CALL];
    assert_eq!(call["root"], root);
    assert_eq!(call["attributable"], true);
    assert_eq!(call["task_started_at"], 120.0);

    fixture.write("ours.rs", "shell output")?;
    fixture.write("held.rs", "peer output")?;
    receipts
        .record_worktree_shell_writes(&event, &OWNER, None)
        .await?;

    let stored = fixture.variables(OWNER).await?;
    assert!(stored["worktree_shell_calls"].is_null(), "{stored}");
    assert_eq!(stored["task_edited_files"][&task], json!(["ours.rs"]));
    assert_eq!(
        stored["task_edited_checkout_times"][&task][root],
        json!({"ours.rs": 150.0})
    );
    assert_eq!(stored["session_edited_files"], json!(["ours.rs"]));
    assert_eq!(fixture.had_edits(OWNER).await?, Some(true));
    Ok(())
}

#[tokio::test]
async fn mixed_formatter_calls_credit_the_combined_checkout_diff() -> anyhow::Result<()> {
    for (label, command, mixed) in [
        ("formatter only", "cargo fmt -p probe", false),
        (
            "explicit write",
            "cargo fmt -p probe && printf 'source change' > ours.rs",
            true,
        ),
        (
            "script and formatter",
            "uv run --no-sync python fixture.py && cargo fmt -p probe",
            true,
        ),
    ] {
        let fixture = Fixture::new().await?;
        register(&fixture, MACHINE).await?;
        let root = fixture.root()?;
        let task = TASK.to_string();
        fixture.write("owned.rs", "owned preimage")?;
        fixture.write("unowned.rs", "already dirty")?;
        let mut owner = bound_call(root);
        owner["task_edited_checkout_hashes"] =
            json!({(&task): {(root): {"owned.rs": blob("owned preimage")}}});
        owner["task_edited_checkout_times"] = json!({(&task): {(root): {"owned.rs": 100.0}}});
        fixture.seed(OWNER, &owner).await?;
        fixture
            .seed(
                PEER,
                &json!({
                    "session_dirty_files": ["held.rs"],
                    "session_dirty_file_checkouts": {(root): ["held.rs"]},
                }),
            )
            .await?;
        let lanes = lanes(&fixture, None);
        let receipts = receipts(&lanes, LOCAL);
        let mut shell = event(&fixture, SessionSource::Claude, bash(command))?;
        // Provider metadata cannot override the classification of the input.
        shell
            .data
            .insert("canonical_mixed_formatter_mutation".into(), json!(!mixed));
        shell.event_type = HookEventType::BeforeTool;
        lanes
            .tool_attribution(LOCAL)
            .services
            .normalize(EpochScope::Local, &mut shell)
            .await
            .map_err(|_| anyhow::anyhow!("{label}: shell command did not normalize"))?;
        assert_eq!(shell.data["canonical_formatter_mutation"], true, "{label}");
        receipts.begin(&shell, &OWNER).await?;
        let begun = fixture.variables(OWNER).await?;
        let call = &begun["worktree_shell_calls"][CALL];
        assert_eq!(call["root"], root, "{label}: registered checkout");
        assert_eq!(call["attributable"], true, "{label}: selected claim");
        assert_eq!(
            begun["task_edited_checkout_hashes"][&task][root]["owned.rs"],
            blob("owned preimage"),
            "{label}: starting ownership"
        );

        // Supply file effects without invoking a formatter or script.
        fixture.write("owned.rs", "formatted owned bytes")?;
        fixture.write("unowned.rs", "formatted dirty bytes")?;
        fixture.write("held.rs", "peer output")?;
        if mixed {
            fixture.write("ours.rs", "source change")?;
        }
        shell.event_type = HookEventType::AfterTool;
        receipts
            .record_worktree_shell_writes(&shell, &OWNER, None)
            .await?;

        let stored = fixture.variables(OWNER).await?;
        assert!(stored["worktree_shell_calls"][CALL].is_null(), "{label}");
        let mut expected = json!({"owned.rs": blob("formatted owned bytes")});
        if mixed {
            expected["ours.rs"] = json!(blob("source change"));
            expected["unowned.rs"] = json!(blob("formatted dirty bytes"));
        }
        assert_eq!(
            stored["task_edited_checkout_hashes"][&task][root], expected,
            "{label}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_shell_call_without_a_binding_snapshots_then_adopts_claimed_paths() -> anyhow::Result<()>
{
    let fixture = Fixture::new().await?;
    register(&fixture, MACHINE).await?;
    let root = fixture.root()?;
    let task = TASK.to_string();
    fixture.write("owned.rs", "before")?;
    fixture
        .seed(
            OWNER,
            &json!({
                "claimed_tasks": {(&task): "#1"},
                "task_edited_checkout_hashes": {(&task): {(root): {"owned.rs": blob("before")}}},
                "task_edited_checkout_times": {(&task): {(root): {"owned.rs": 100.0}}},
            }),
        )
        .await?;
    let lanes = lanes(&fixture, None);
    let receipts = receipts(&lanes, LOCAL);
    let event = event(&fixture, SessionSource::Claude, bash("make files"))?;

    receipts.begin(&event, &OWNER).await?;
    assert_eq!(
        fixture.variables(OWNER).await?["claimed_shell_snapshots"][CALL],
        json!({
            "checkout_root": root,
            "owned": {"owned.rs": {"task_id": task, "digest": blob("before")}},
            "output_path": null,
        })
    );

    fixture.write("owned.rs", "after")?;
    fixture.write("unowned.rs", "after")?;
    receipts.adopt_shell_writes(&event, &OWNER, None).await?;

    let stored = fixture.variables(OWNER).await?;
    assert!(stored["claimed_shell_snapshots"].is_null(), "{stored}");
    assert_eq!(
        stored["task_edited_checkout_hashes"][&task][root],
        json!({"owned.rs": blob("after")})
    );
    Ok(())
}

/// A shell that owns one background job, in the job's own process group, holding `output`
/// open. Both exit when the shell's stdin closes.
struct OwnerShell {
    child: Child,
    job: u32,
}

impl OwnerShell {
    fn spawn(output: &str) -> anyhow::Result<Self> {
        let mut child = Command::new("bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                "set -m; exec 3<&0; (echo ready; exec cat <&3) > \"$1\" & echo $!; wait",
                "owner",
                output,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut line = String::new();
        BufReader::new(child.stdout.take().context("owner stdout")?).read_line(&mut line)?;
        let job = line.trim().parse().context("background job pid")?;
        Ok(Self { child, job })
    }
}

impl Drop for OwnerShell {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn a_background_shell_call_defers_with_the_job_tree_of_its_owner() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    register(&fixture, MACHINE).await?;
    let root = fixture.root()?;
    fixture.seed(OWNER, &bound_call(root)).await?;
    let output_dir = tempfile::tempdir()?;
    let output = output_dir.path().canonicalize()?.join("job.log");
    let output = output.to_str().context("output path is not UTF-8")?;
    let shell = OwnerShell::spawn(output)?;
    // The job has opened its output once its first line is there.
    tokio::time::timeout(Duration::from_secs(10), async {
        while fs::read_to_string(output).unwrap_or_default().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("the background job did not start")?;
    let owner = process_birth_identity(shell.child.id()).context("owner identity")?;
    let terminal = json!({
        "parent_pid": shell.child.id(),
        "parent_create_time": owner.created_at,
        "parent_name": owner.name,
    });
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
            &[&OWNER, &terminal],
        )
        .await?;
    let lanes = lanes(&fixture, None);
    let receipts = receipts(&lanes, LOCAL);
    let mut data = bash("make files");
    let before = event(&fixture, SessionSource::Claude, data.clone())?;
    receipts.begin(&before, &OWNER).await?;
    data["tool_output"] = json!({
        "stdout": "",
        "backgroundTaskId": "job",
        "stderr": format!("Output is being written to: {output}."),
    });
    let after = event(&fixture, SessionSource::Claude, data)?;

    let tree = receipts
        .receipt_job_tree(&after, &OWNER)
        .await?
        .context("the running job has a tree")?;
    let proof = json!(tree);
    let groups: Vec<_> = proof["groups"]
        .as_object()
        .context("job groups")?
        .keys()
        .collect();
    assert_eq!(groups, [&shell.job.to_string()]);

    fixture.write("ours.rs", "partial output")?;
    receipts
        .record_worktree_shell_writes(&after, &OWNER, Some(&tree))
        .await?;

    let stored = fixture.variables(OWNER).await?;
    let call = &stored["worktree_shell_calls"][CALL];
    assert_eq!(call["job_id"], "job");
    assert_eq!(call["output_path"], output);
    assert_eq!(call["job_tree"], proof);
    assert!(stored["task_edited_files"].is_null(), "{stored}");
    assert_ne!(fixture.had_edits(OWNER).await?, Some(true));
    Ok(())
}

/// The owner reads the hub's disk, so it answers only for the hub's own machine.
#[tokio::test]
async fn a_delivery_from_another_machine_leaves_no_receipt() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    register(&fixture, FAR_MACHINE).await?;
    let seeded = bound_call(fixture.root()?);
    fixture.seed(FAR, &seeded).await?;
    let lanes = lanes(&fixture, None);
    let receipts = receipts(&lanes, REMOTE);
    let event = event(&fixture, SessionSource::Claude, bash("make files"))?;

    receipts.begin(&event, &FAR).await?;

    assert_eq!(fixture.variables(FAR).await?, seeded);
    Ok(())
}
