use chrono::{DateTime, Utc};
use gobby_agents::spawn_initial_variables::{
    SpawnLocalContext, SpawnVariableFacts, SpawnVariableReasoning, build_initial_variables,
};
use gobby_agents::spawn_prepare::{FreshSpawn, SpawnTaskLease, prepare_fresh_spawn_in};
use gobby_agents::spawn_resume_metadata::{ResumeLaunchFacts, build_resume_metadata};
use gobby_core::postgres_pool::Transaction;
use gobby_tasks::refs::resolve_mcp_task_reference_in;
use gobby_terminals::repository::{self, Backend, Ownership, State, Terminal};
use gobby_terminals::workspace_placement::{PlacementAttempt, insert_pending, reserve_spawn_pane};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::agent_spawn_facts::{active_spawn_counts, slot_cap};
use crate::hub_launch::composition::LaunchIdentity;
use crate::node_commands::Sandbox;

use super::SpawnHost;
use super::preflight::Selection;
use super::request::{SpawnArgs, refusal, refusal_on, routed_refusal};

pub(super) struct Attempt {
    pub identity: LaunchIdentity,
    pub claimed_task: Option<Uuid>,
    pub docs_task: bool,
    pub actor: Uuid,
    pub seat: Seat,
    pub placement: Option<PlacementAttempt>,
}

pub(super) struct Reservation {
    pub run: Uuid,
    pub child: Uuid,
    pub terminal: Uuid,
    pub placement: Option<PlacementAttempt>,
}

impl Reservation {
    pub(super) fn new(selection: &Selection, args: &SpawnArgs) -> Result<Self, Value> {
        let run = match args.reserved_run_id.as_deref() {
            Some(value) => {
                Uuid::parse_str(value).map_err(|_| refusal("Invalid reserved_run_id"))?
            }
            None => Uuid::new_v4(),
        };
        let child = selection
            .resume
            .as_ref()
            .map_or_else(Uuid::new_v4, |seat| seat.target.session_id);
        let terminal = Uuid::new_v4();
        let placement = selection.placement.as_ref().map(|_| PlacementAttempt {
            pane_id: Uuid::new_v4(),
            terminal_id: terminal,
            attempt_id: run,
        });
        Ok(Self {
            run,
            child,
            terminal,
            placement,
        })
    }
}

pub(super) enum Seat {
    Fresh,
    Resumed { previous_run: Option<Uuid> },
}

pub(super) struct Task {
    id: Uuid,
    seq: Option<i32>,
    claimant: Option<Uuid>,
    actionable: bool,
    docs: bool,
}

/// Python's `is_task_actionable`, evaluated on a persisted, locked task row.
pub(super) const TASK_ACTIONABLE: &str =
    "closed_at IS NULL AND escalated_at IS NULL AND is_escalated IS NOT TRUE";

pub(super) async fn lock_task(
    tx: &Transaction<'_>,
    project: Uuid,
    reference: &str,
) -> anyhow::Result<Option<Task>> {
    let Ok(id) = resolve_mcp_task_reference_in(tx, reference, &project.to_string()).await? else {
        return Ok(None);
    };
    let id = Uuid::parse_str(&id)?;
    let query = format!(
        "SELECT id, seq_num, claimed_by_session_id, ({TASK_ACTIONABLE}),
                COALESCE(category = 'docs', false)
         FROM tasks WHERE project_id = $1 AND id = $2 FOR UPDATE"
    );
    let row = tx.query_opt(&query, &[&project, &id]).await?;
    row.map(|row| {
        Ok(Task {
            id: row.try_get(0)?,
            seq: row.try_get(1)?,
            claimant: row.try_get(2)?,
            actionable: row.try_get(3)?,
            docs: row.try_get(4)?,
        })
    })
    .transpose()
}

/// The terminal row a launch attempt stores before its process exists.
pub(super) fn pending_terminal(
    identity: &LaunchIdentity,
    terminal: Uuid,
    spawn_key: Uuid,
    title: Option<&str>,
    now: DateTime<Utc>,
) -> Terminal {
    Terminal {
        id: terminal,
        backend: Backend::Native,
        ownership: Ownership::Gobby,
        state: State::Pending,
        spawn_key: Some(spawn_key.to_string()),
        machine_id: identity.machine_id,
        project_id: identity.project_id,
        session_id: Some(identity.child_session_id),
        agent_run_id: Some(identity.run_id),
        locator: None,
        locator_key: None,
        title: title.map(str::to_owned),
        host_epoch: None,
        rows: None,
        cols: None,
        attempt_generation: 1,
        attempt_started_at: now,
        process: None,
        unresolved_writes: json!({}),
        automatic_write_quarantined_at: None,
        automatic_write_quarantine_action_key: None,
        created_at: now,
        updated_at: now,
        liveness_at: None,
    }
}

pub(super) async fn prepare(
    host: &SpawnHost,
    tx: &Transaction<'_>,
    selection: &Selection,
    args: &SpawnArgs,
    locked_task: Option<Task>,
    reservation: &Reservation,
    launch_policy: (Option<&Value>, &Sandbox),
) -> anyhow::Result<Result<Attempt, Value>> {
    let (write_grant, sandbox) = launch_policy;
    let local = host.machine;
    let generation = host.generation;
    let parent = selection.authority.parent.id;
    let actor = selection.authority.actor.id;
    let project = selection.project;
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended('agent-spawn:' || $1::uuid::text, 0))",
        &[&project],
    )
    .await?;
    let counts = active_spawn_counts(tx, project, parent).await?;
    let cap = slot_cap(tx).await?;
    if counts.total >= i64::from(cap) {
        let mut answer = refusal_on(
            selection.machine != local,
            "project_cap_reached",
            format!(
                "max_active_agents cap reached ({}/{}); {} of these were spawned by this session",
                counts.total, cap, counts.spawned_by_parent
            ),
        );
        answer["cap_reached"] = json!(true);
        return Ok(Err(answer));
    }
    if selection.machine != local {
        let terminal_count: i64 = tx
            .query_one(
                "SELECT COUNT(*) FROM terminals WHERE machine_id = $1
                 AND state IN ('pending', 'live', 'orphaned')",
                &[&selection.machine],
            )
            .await?
            .try_get(0)?;
        if terminal_count >= i64::from(cap) {
            return Ok(Err(routed_refusal(
                "machine_cap_reached",
                format!("{} is at its agent limit", selection.machine),
            )));
        }
    }
    let task_refusal = |task_id: Value, error: String| {
        let mut answer = refusal_on(selection.machine != local, "task_refused", error);
        answer["skipped"] = json!(true);
        answer["task_id"] = task_id;
        answer
    };
    let task = match args.task_id.as_deref() {
        Some(reference) => match locked_task {
            Some(task) => {
                if !task.actionable && !args.allow_closed_task {
                    let display = task
                        .seq
                        .map_or_else(|| reference.to_owned(), |seq| format!("#{seq}"));
                    return Ok(Err(task_refusal(
                        json!(task.id),
                        format!("Task {display} is not actionable; refusing to spawn agent"),
                    )));
                }
                // A resumed seat may still hold its own task.
                if args.claim
                    && task
                        .claimant
                        .is_some_and(|claimant| claimant != actor && claimant != reservation.child)
                {
                    return Ok(Err(refusal("Task is claimed by another session")));
                }
                if args.claim
                    && tx
                        .query_opt(
                            "SELECT 1 FROM task_dispatch_mutex
                             WHERE task_id = $1 AND lease_until >= now()",
                            &[&task.id],
                        )
                        .await?
                        .is_some()
                {
                    return Ok(Err(refusal("Task already has a spawn in progress")));
                }
                Some(task)
            }
            None => {
                return Ok(Err(task_refusal(
                    json!(reference),
                    "Task was not found in the launch project".into(),
                )));
            }
        },
        None => None,
    };
    let task_id = task.as_ref().map(|task| task.id);
    let task_ref = task_id.map(|id| id.to_string());
    let task_seq = task
        .as_ref()
        .and_then(|task| task.seq)
        .and_then(|seq| u64::try_from(seq).ok());
    let claimed_task = task
        .as_ref()
        .filter(|task| task.actionable && args.claim)
        .map(|task| task.id);
    let Reservation {
        run,
        child,
        terminal,
        placement,
    } = *reservation;
    let now = Utc::now();
    let workflow = args
        .workflow
        .as_deref()
        .or_else(|| selection.body["workflows"]["pipeline"].as_str());
    let mode = selection.execution_mode(args);
    if !matches!(mode, "one_shot" | "interactive") {
        return Ok(Err(refusal(
            "execution_mode must be one_shot or interactive",
        )));
    }
    let resolved_reasoning = selection.reasoning(args);
    let reasoning = SpawnVariableReasoning {
        requested_effort: resolved_reasoning.requested_effort.as_deref(),
        effective_effort: resolved_reasoning.effective_effort.as_deref(),
        required: resolved_reasoning.reasoning_required,
        status: resolved_reasoning.status.as_str(),
    };
    let parent_text = parent.to_string();
    let project_text = project.to_string();
    let worktree_id = selection.checkout.worktree.map(|id| id.to_string());
    let clone_id = selection.checkout.clone.map(|id| id.to_string());
    let empty = Map::new();
    let configured = selection.body["workflows"]["variables"]
        .as_object()
        .unwrap_or(&empty);
    let mut variables = build_initial_variables(
        configured,
        &SpawnVariableFacts {
            reasoning: Some(reasoning),
            execution_mode: mode,
            task_id: task_ref.as_deref(),
            task_seq_num: task_seq,
            parent_session_id: &parent_text,
            enhanced_prompt: &args.prompt,
            branch_name: selection.checkout.branch.as_deref(),
            worktree_id: worktree_id.as_deref(),
            clone_id: clone_id.as_deref(),
            reused_worktree: worktree_id.is_some(),
            local_context: selection
                .endpoint
                .as_ref()
                .and_then(|endpoint| endpoint.local_context.as_ref())
                .map(|(route, observation)| SpawnLocalContext {
                    route,
                    observation: Some(observation),
                }),
            ..SpawnVariableFacts::default()
        },
    );
    variables.insert("_agent_type".into(), json!(&args.agent));
    if let Some(context) = &args.seat_context {
        variables.insert("seat_context".into(), json!(context));
    }
    let cwd = &selection.checkout.cwd;
    let sandbox = serde_json::to_value(sandbox)?;
    let sandbox = sandbox.as_object().unwrap_or(&empty);
    let mut metadata = build_resume_metadata(&ResumeLaunchFacts {
        provider: &selection.provider,
        model: selection.model.as_deref(),
        requested_reasoning_effort: reasoning.requested_effort,
        effective_reasoning_effort: reasoning.effective_effort,
        reasoning_required: reasoning.required,
        reasoning_status: reasoning.status,
        reasoning_message: resolved_reasoning.message.as_deref(),
        sandbox_config: sandbox,
        cwd,
        project_id: &project_text,
        project_path: &selection.root,
        parent_session_id: &parent_text,
        checkout_mode: selection.checkout.mode_name(),
        worktree_id: worktree_id.as_deref(),
        clone_id: clone_id.as_deref(),
        branch_name: selection.checkout.branch.as_deref(),
        base_branch: args.base_branch.as_deref().unwrap_or(""),
        base_commit_sha: None,
        task_id: task_ref.as_deref(),
        task_ref: args.task_id.as_deref(),
        stage_name: None,
        agent_slug: Some(&args.agent),
        workflow,
        initial_variables: &variables,
        prewarm_pre_commit_store: false,
        placement: args.placement.as_ref().and_then(Value::as_object),
    });
    // The next resume of this seat keeps the choice.
    metadata["claim"] = json!(args.claim);
    metadata["caller_session_id"] = json!(actor);
    metadata["spawn_host_generation"] = json!(generation);
    metadata["execution_mode"] = json!(mode);
    if mode == "interactive" && selection.body["idle_ttl_seconds"].is_number() {
        metadata["idle_ttl_seconds"] = selection.body["idle_ttl_seconds"].clone();
    }
    if selection.machine == local {
        metadata["native_spawn_phase"] = json!("prepare");
        metadata["native_spawn_cleanup"] = json!(args.cleanup_isolation_on_failure);
        metadata["native_spawn_claim_requested"] = json!(args.claim);
    }
    let seat = match &selection.resume {
        Some(resume) => {
            let previous_run = resume.target.agent_run_id;
            metadata["resumed_spawn"] = json!({"previous_run": previous_run});
            Seat::Resumed { previous_run }
        }
        None => Seat::Fresh,
    };
    metadata["notify_parent_on_completion"] = json!(args.notify_parent_on_completion);
    if let Some(grant) = write_grant {
        metadata["external_write_grant"] = grant.clone();
    }
    let holder = run.to_string();
    let spawn = FreshSpawn {
        child_id: child,
        run_id: run,
        external_id: None,
        parent_session_id: parent,
        project_id: project,
        machine_id: selection.machine,
        provider: &selection.provider,
        agent_name: Some(&args.agent),
        spawned_by_agent_id: selection.authority.actor.agent.as_deref(),
        workflow_name: workflow,
        git_branch: selection.checkout.branch.as_deref(),
        workspace_path: Some(cwd),
        owns_workspace: selection.machine == host.machine,
        is_local: selection
            .endpoint
            .as_ref()
            .is_some_and(|endpoint| endpoint.launch.is_local),
        sandbox_enabled: true,
        sandbox_policy_hash: None,
        prompt: &args.prompt,
        model: selection.launch_model(),
        reasoning,
        reasoning_message: resolved_reasoning.message.as_deref(),
        timeout_seconds: selection.run_timeout(args).map(|seconds| seconds as f32),
        worktree_id: selection.checkout.worktree,
        clone_id: selection.checkout.clone,
        claimed_session_id: claimed_task.map(|_| child),
        task_lease: claimed_task.map(|task_id| SpawnTaskLease {
            task_id,
            holder: &holder,
            now,
        }),
        initial_variables: &variables,
        resume_metadata: metadata.as_object(),
    };
    if let Some(resume) = &selection.resume {
        gobby_agents::spawn_prepare::prepare_resume_spawn_in(
            tx,
            &spawn,
            resume.target.agent_run_id,
        )
        .await?;
    } else {
        prepare_fresh_spawn_in(tx, &spawn).await?;
        if selection.body["step_workflow"].is_object() {
            gobby_agents::step_instances::insert_step_instance(tx, child, &selection.body, None)
                .await?;
        }
    }
    tx.execute(
        "UPDATE sessions SET agent_depth = $2 WHERE id = $1",
        &[&child, &selection.depth],
    )
    .await?;
    // The worker names a local terminal by its own id. A node names it by the run.
    let spawn_key = if selection.machine == local {
        terminal
    } else {
        run
    };
    let identity = LaunchIdentity {
        attempt_id: run,
        machine_id: selection.machine,
        project_id: project,
        run_id: run,
        child_session_id: child,
        parent_session_id: parent,
        terminal_id: Some(terminal),
    };
    let terminal_row = pending_terminal(&identity, terminal, spawn_key, Some(&args.agent), now);
    if let (Some(attempt), Some(target)) = (placement, &selection.placement) {
        reserve_spawn_pane(tx, target, attempt, selection.machine, project).await?;
        insert_pending(tx, attempt, &terminal_row).await?;
    } else {
        repository::insert(tx, &terminal_row).await?;
    }
    tx.execute(
        "UPDATE agent_runs SET task_id = $2, terminal_id = $3 WHERE id = $1",
        &[&run, &task_id, &terminal],
    )
    .await?;
    Ok(Ok(Attempt {
        identity,
        claimed_task,
        docs_task: task.is_some_and(|task| task.docs),
        actor,
        seat,
        placement,
    }))
}
