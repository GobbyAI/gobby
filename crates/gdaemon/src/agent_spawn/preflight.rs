use gobby_agents::spawn_launch_model::{
    LaunchModelAgent, LaunchModelInput, LaunchModelPolicy, LaunchReasoning,
    agent_provider_for_spawn, launch_reasoning_request, select_launch_model,
};
use gobby_agents::spawn_provider::{SpawnProviderInput, resolve_spawn_provider};
use gobby_agents::spawn_reasoning::{
    SpawnReasoningInput, SpawnReasoningResolution, resolve_spawn_reasoning,
};
use gobby_agents::spawn_resume::{ResolvedResume, ResumeResolveError, resolve_resume};
use gobby_agents::spawn_resume_admission::{ResumeDefinition, ResumeRefusal};
use gobby_agents::spawn_resume_context::{ResumeRequest, ResumeRoute};
use gobby_agents::spawn_resume_plan::ResumeAdmissionRequest;
use gobby_core::capabilities::holds_capability;
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use gobby_projects::projects::model_policy::read_model_policy_in;
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use gobby_templates::{Definition, resolve_definition};
use gobby_terminals::workspace_placement::PlacementTarget;
use serde_json::{Value, json};
use uuid::Uuid;

use super::SpawnEndpoint;
use super::authority::{Authority, parse_uuid, resolve_authority};
use super::checkout::{self, Checkout, CheckoutScope};
use super::request::{SpawnArgs, refusal, refusal_on};

pub(super) struct Selection {
    pub authority: Authority,
    pub project: Uuid,
    pub machine: Uuid,
    pub depth: i32,
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub body: Value,
    pub root: String,
    pub checkout: Checkout,
    pub project_name: String,
    pub build_root: String,
    pub network: Option<String>,
    pub placement: Option<PlacementTarget>,
    pub resume: Option<ResolvedResume>,
    /// What `model` selects, once it is ready.
    pub endpoint: Option<SpawnEndpoint>,
}

impl Selection {
    /// The model the provider runs. `model` keeps the selector.
    pub(super) fn launch_model(&self) -> Option<&str> {
        self.endpoint
            .as_ref()
            .map(|endpoint| endpoint.launch.model.as_str())
            .or(self.model.as_deref())
    }

    /// A resumed seat keeps its last run's open task and claim choice.
    pub(super) fn inherit_task(&self, args: &mut SpawnArgs, local: Uuid) {
        let Some(resume) = &self.resume else {
            return;
        };
        let context = resume
            .seat_context(&ResumeRequest {
                route: if self.machine == local {
                    ResumeRoute::Local
                } else {
                    ResumeRoute::Remote
                },
                task_id: args.task_id.as_deref(),
                claim: args.claim,
                checkout_mode: args.checkout_mode.as_deref(),
                worktree_id: args.worktree_id.as_deref(),
                clone_id: args.clone_id.as_deref(),
                project_path: args.project_path.as_deref(),
                project_path_explicit: args.project_path.is_some(),
            })
            .context;
        let (task_id, claim) = (context.task_id.map(str::to_owned), context.claim);
        args.task_id = task_id;
        args.claim = claim;
    }

    pub(super) fn execution_mode<'a>(&'a self, args: &'a SpawnArgs) -> &'a str {
        args.execution_mode.as_deref().unwrap_or_else(|| {
            if self.resume.is_some() {
                "interactive"
            } else {
                self.body["execution_mode"].as_str().unwrap_or("one_shot")
            }
        })
    }

    pub(super) fn run_timeout(&self, args: &SpawnArgs) -> Option<f64> {
        args.timeout
            .or_else(|| self.body["timeout"].as_f64())
            .filter(|seconds| *seconds > 0.0)
    }

    pub(super) fn reasoning(&self, args: &SpawnArgs) -> SpawnReasoningResolution {
        resolve_spawn_reasoning(SpawnReasoningInput {
            provider: &self.provider,
            model: self.model.as_deref(),
            requested_effort: self.effort.as_deref(),
            reasoning_required: args
                .reasoning_required
                .or_else(|| self.body["reasoning_required"].as_bool())
                .unwrap_or(false),
            transport_supports_effort: matches!(
                self.provider.as_str(),
                "agy" | "claude" | "codex" | "droid" | "grok"
            ),
            ..SpawnReasoningInput::default()
        })
    }
}

pub(super) async fn definition(
    tx: &Transaction<'_>,
    name: &str,
    project: Option<Uuid>,
) -> Result<Option<(bool, Value)>, Value> {
    match resolve_definition(tx, name, project).await {
        Ok(Definition::Found(found)) => Ok(Some((found.enabled, found.body.normalized().clone()))),
        Ok(Definition::Missing | Definition::Invalid) if name == "default" => {
            Ok(Some((true, json!({"name": "default"}))))
        }
        Ok(Definition::Missing | Definition::Invalid) => Ok(None),
        Err(_) => Err(refusal("Agent definition could not be read")),
    }
}

fn capabilities(body: &Value) -> Vec<String> {
    body["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The machine that owns the session a resume names. Admission refuses an unknown one.
async fn resume_machine(
    tx: &Transaction<'_>,
    reference: &str,
    project: Uuid,
) -> Result<Option<Uuid>, TransactionError> {
    let SessionReference::Found(session) =
        resolve_session_ref(tx, reference, Some(project)).await?
    else {
        return Ok(None);
    };
    let row = tx
        .query_opt("SELECT machine_id FROM sessions WHERE id = $1", &[&session])
        .await?;
    match row {
        Some(row) => Ok(row.try_get(0).map_err(RowError::from)?),
        None => Ok(None),
    }
}

async fn may_spawn(
    tx: &Transaction<'_>,
    authority: &Authority,
    target: &str,
    project: Uuid,
    network: Option<&str>,
) -> Result<bool, Value> {
    let caller_body = match authority.actor.agent.as_deref() {
        Some(caller) => match definition(tx, caller, authority.actor.project).await? {
            Some((true, body)) => Some(body),
            _ => return Ok(false),
        },
        None => None,
    };
    let scope = caller_body
        .as_ref()
        .and_then(|body| body["spawnable_agents"].as_array());
    let capabilities = caller_body.as_ref().map(capabilities).unwrap_or_default();
    if network.is_some()
        && caller_body.is_some()
        && !holds_capability(
            &capabilities,
            gobby_workflows::condition::helpers::spawn::OVERRIDE_SPAWN_NETWORK,
        )
    {
        return Err(refusal("Caller is not authorized to override network"));
    }
    let mut seen = Vec::new();
    let mut candidate = target.to_owned();
    for _ in 0..=gobby_workflows::condition::helpers::spawn::FALLBACK_CHAIN_MAX_HOPS {
        if caller_body.is_some()
            && !scope.is_some_and(|names| {
                names.as_slice() == [json!("*")]
                    || names
                        .iter()
                        .any(|name| name.as_str() == Some(candidate.as_str()))
            })
        {
            return Ok(false);
        }
        seen.push(candidate.clone());
        let Some((_, body)) = definition(tx, &candidate, Some(project)).await? else {
            return Ok(true);
        };
        if body["spawner_capabilities"]
            .as_array()
            .is_some_and(|required| {
                !required.is_empty()
                    && !required
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|required| holds_capability(&capabilities, required))
            })
        {
            return Ok(false);
        }
        match body["fallback_agent"]
            .as_str()
            .filter(|name| !name.is_empty())
        {
            Some(next) if !seen.iter().any(|seen| seen == next) => candidate = next.to_owned(),
            _ => return Ok(true),
        }
    }
    Ok(false)
}

pub(super) async fn select(
    tx: &Transaction<'_>,
    ctx: &ToolContext,
    args: &SpawnArgs,
    local: Uuid,
) -> Result<Result<Selection, Value>, TransactionError> {
    let authority = match resolve_authority(tx, ctx, args).await? {
        Ok(authority) => authority,
        Err(error) => return Ok(Err(refusal(error))),
    };
    let Some(project) = authority.parent.project_id else {
        return Ok(Err(refusal("Reporting parent has no project")));
    };
    match may_spawn(
        tx,
        &authority,
        &args.agent,
        project,
        args.network.as_deref(),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            return Ok(Err(refusal(format!(
                "spawnable_agents: caller may not spawn '{}' or its target-project fallback chain",
                args.agent
            ))));
        }
        Err(error) => return Ok(Err(error)),
    }
    if let Some(error) = args.refusal() {
        return Ok(Err(error));
    }
    // A resumed seat runs on its own machine, whatever the call names.
    let seat_machine = match args.resume_session_id.as_deref() {
        Some(reference) => resume_machine(tx, reference, project).await?,
        None => None,
    }
    .map(|machine| machine.to_string());
    let machine = match seat_machine.as_deref().or(args.machine.as_deref()) {
        Some(reference) => {
            let id = parse_uuid(reference);
            let rows = tx
                .query(
                    "SELECT id, owner_user_id FROM machines
                     WHERE id = $1 OR hostname = $2 ORDER BY id LIMIT 2",
                    &[&id, &reference],
                )
                .await?;
            let [row] = rows.as_slice() else {
                return Ok(Err(super::request::routed_refusal(
                    "machine_not_found",
                    "Launch machine was not found or is ambiguous",
                )));
            };
            let owner: Option<Uuid> = row.try_get(1).map_err(RowError::from)?;
            if owner != Some(authority.actor.owner) {
                return Ok(Err(super::request::routed_refusal(
                    "machine_not_owned",
                    "Caller does not own the launch machine",
                )));
            }
            row.try_get(0).map_err(RowError::from)?
        }
        None => authority.parent.machine_id,
    };
    let depth = match authority.child_depth() {
        Ok(depth) => depth,
        Err(error) => return Ok(Err(refusal_on(machine != local, "spawn_refused", error))),
    };
    if machine == local && !authority.parent_explicit {
        return Ok(Err(refusal("parent_session_id is required")));
    }
    let placement = match placement(tx, args, machine, local, project).await? {
        Ok(placement) => placement,
        Err(error) => return Ok(Err(error)),
    };
    let body = match definition(tx, &args.agent, Some(project)).await {
        Ok(Some((true, body))) => body,
        Ok(_) => {
            return Ok(Err(refusal(format!(
                "Agent '{}' was not found or is disabled",
                args.agent
            ))));
        }
        Err(error) => return Ok(Err(error)),
    };
    let resume_request = ResumeAdmissionRequest {
        project_id: Some(project),
        provider: args.provider.as_deref(),
        destination: Some(ResumeDefinition {
            name: &args.agent,
            enabled: true,
            accepts_retype: holds_capability(&capabilities(&body), "accept_resume_retype"),
        }),
        model: args.model.as_deref(),
        reasoning_effort: args.reasoning_effort.as_deref(),
    };
    let resume = match args.resume_session_id.as_deref() {
        Some(reference) => match resolve_resume(tx, reference, None, &resume_request).await {
            Ok(resumed) => Some(resumed),
            Err(ResumeResolveError::Refused {
                refusal: ResumeRefusal::SessionLive,
                ..
            }) => {
                return Ok(Err(refusal_on(
                    machine != local,
                    "resume_refused",
                    format!("Resume target {reference} is still live (active)"),
                )));
            }
            Err(ResumeResolveError::Refused {
                refusal: ResumeRefusal::WrongProject,
                ..
            }) => {
                return Ok(Err(refusal_on(
                    machine != local,
                    "resume_refused",
                    format!("Resume target {reference} belongs to another project"),
                )));
            }
            Err(_) => {
                return Ok(Err(refusal_on(
                    machine != local,
                    "resume_refused",
                    "Resume target is unavailable",
                )));
            }
        },
        None => None,
    };
    if let Some(resumed) = &resume
        && tx
            .query_opt(
                "SELECT s.id FROM sessions s JOIN machines m ON m.id = s.machine_id
                 WHERE s.id = $1 AND m.id = $2 AND m.owner_user_id = $3",
                &[&resumed.target.session_id, &machine, &authority.actor.owner],
            )
            .await?
            .is_none()
    {
        return Ok(Err(super::request::routed_refusal(
            "resume_refused",
            "Resume target is unavailable on the launch machine",
        )));
    }
    let policy = match read_model_policy_in(tx, Some(project)).await {
        Ok(policy) => policy,
        Err(_) => return Ok(Err(refusal("Could not read project launch model policy"))),
    };
    let default = policy
        .defaults
        .get(&args.agent)
        .map(|default| &default.primary);
    let agent = Some(LaunchModelAgent {
        name: &args.agent,
        provider: body["provider"].as_str(),
        model: body["model"].as_str(),
        policy: default.map(|default| LaunchModelPolicy {
            provider: &default.provider,
            model: &default.model,
        }),
    });
    // A resumed seat keeps its provider and stands in for what the caller leaves open. What
    // neither names is chosen as for a fresh launch.
    let (provider, requested_model, requested_effort) = match &resume {
        Some(resumed) => {
            let defaults = resumed.launch_defaults(&resume_request);
            (
                defaults.provider.to_owned(),
                defaults.model,
                defaults.reasoning_effort,
            )
        }
        None => {
            let provider = match resolve_spawn_provider(SpawnProviderInput {
                explicit_provider: args.provider.as_deref(),
                model: args.model.as_deref(),
                agent_provider: agent_provider_for_spawn(agent, args.model.as_deref()),
                caller_source: Some(&authority.actor.source),
                parent_source: Some(&authority.parent.source),
            }) {
                Ok(provider) => provider,
                Err(_) => return Ok(Err(refusal("Could not resolve launch provider"))),
            };
            (
                provider,
                args.model.as_deref(),
                args.reasoning_effort.as_deref(),
            )
        }
    };
    let denylist: Vec<_> = policy.denylist.iter().map(String::as_str).collect();
    let choice = match select_launch_model(LaunchModelInput {
        provider: &provider,
        explicit_model: requested_model,
        agent,
        denylist: &denylist,
    }) {
        Ok(choice) => choice,
        Err(_) => return Ok(Err(refusal("Could not resolve launch model"))),
    };
    let model = Some(choice.model.to_owned());
    let effort = launch_reasoning_request(
        &choice.source,
        LaunchReasoning {
            effort: requested_effort,
            required: args.reasoning_required,
        },
        default.and_then(|default| default.reasoning_effort.as_deref()),
        LaunchReasoning {
            effort: body["reasoning_effort"].as_str(),
            required: body["reasoning_required"].as_bool(),
        },
    )
    .effort
    .map(str::to_owned);
    let root = tx.query_opt(
        "SELECT c.root_path, p.name FROM project_checkouts c JOIN projects p ON p.id = c.project_id
         WHERE c.project_id = $1 AND c.machine_id = $2 AND p.deleted_at IS NULL
         AND ($3::text IS NULL OR c.root_path = $3) ORDER BY c.root_path LIMIT 1",
        &[&project, &machine, &args.project_path],
    )
    .await?;
    let Some(root) = root else {
        return Ok(Err(refusal(
            "No registered project checkout on the launch machine",
        )));
    };
    let checkout_root: String = root.try_get(0).map_err(RowError::from)?;
    let checkout = match checkout::resolve(
        tx,
        args,
        resume.as_ref(),
        &checkout_root,
        CheckoutScope {
            project,
            machine,
            actor: authority.actor.id,
        },
        body["checkout_mode"].as_str(),
    )
    .await?
    {
        Ok(checkout) => checkout,
        Err(error) => return Ok(Err(refusal(error))),
    };
    Ok(Ok(Selection {
        authority,
        project,
        machine,
        depth,
        provider,
        model,
        effort,
        body,
        root: checkout_root,
        checkout,
        project_name: root.try_get(1).map_err(RowError::from)?,
        build_root: String::new(),
        network: args.network.clone(),
        placement,
        resume,
        endpoint: None,
    }))
}

async fn placement(
    tx: &Transaction<'_>,
    args: &SpawnArgs,
    machine: Uuid,
    local: Uuid,
    project: Uuid,
) -> Result<Result<Option<PlacementTarget>, Value>, TransactionError> {
    let Some(placement) = &args.placement else {
        return Ok(Ok(None));
    };
    if machine != local {
        return Ok(Err(super::request::routed_refusal(
            "remote_placement_unsupported",
            "Placement is not supported for a run on another machine",
        )));
    }
    if let Some(reference) = placement["tab"]["workspace"].as_str() {
        if let Some(workspace) = parse_uuid(reference)
            && tx
                .query_opt(
                    "SELECT id FROM workspaces WHERE id = $1 AND machine_id = $2",
                    &[&workspace, &machine],
                )
                .await?
                .is_some()
        {
            let title = placement["tab"]["title"].as_str().map(str::to_owned);
            return Ok(Ok(Some(PlacementTarget::Tab { workspace, title })));
        }
        return Ok(Err(placement_missing(reference)));
    }
    if let Some(reference) = placement["split"]["pane"].as_str() {
        let axis = placement["split"]["axis"].as_str();
        let Some(axis) = axis.filter(|axis| matches!(*axis, "horizontal" | "vertical")) else {
            return Ok(Err(
                json!({"success": false, "placement_error": "invalid", "error": "Invalid placement split axis"}),
            ));
        };
        if let Some(pane) = parse_uuid(reference) {
            let present = tx
                .query_opt(
                    "SELECT p.id FROM workspace_panes p JOIN workspace_tabs t ON p.tab_id = t.id
                     JOIN workspaces w ON t.workspace_id = w.id
                     WHERE p.id = $1 AND w.machine_id = $2 AND t.project_id = $3",
                    &[&pane, &machine, &project],
                )
                .await?;
            if present.is_some() {
                return Ok(Ok(Some(PlacementTarget::Split {
                    pane,
                    axis: axis.to_owned(),
                })));
            }
        }
        return Ok(Err(placement_missing(reference)));
    }
    Ok(Err(
        json!({"success": false, "placement_error": "invalid", "error": "Invalid spawn placement"}),
    ))
}

fn placement_missing(reference: &str) -> Value {
    json!({"success": false, "placement_error": "not_found",
        "error": format!("No workspace, tab, or pane has id {reference}")})
}
