//! Deferred session materialization: a help prompt defers a materialized session's startup,
//! and its first activity hook runs that startup on the verified session row. Every case
//! runs on a migrated run database on the isolated test hub.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::agent_workspaces::AgentWorkspaceBinding;
use gobby_daemon::front_door::hook_runtime::policy::SessionActivation;
use gobby_daemon::hook_deferred_activation::{
    AgentInstructions, HubDeferredMaterialization, HubMaterializedActivation,
    HubTranscriptRederive, MaterializedActivation, STARTUP_STAGED_EFFECTS, StartupClaimCommit,
    TranscriptRederive, UnboundStep, agent_instructions::HubAgentInstructions,
};
use gobby_daemon::hook_preparation::SessionStartDefinitionActivation;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::activation::DeferredMaterialization;
use gobby_sessions::model::SessionRow;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject, RuleDriver,
    SessionBinding,
};
use gobby_workflows::engine::pass::Outcome;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{
    ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};
use crate::hooks_policy::tool_classes::{PLAIN_TOOL, Registered, TERMINAL_TOOL};

const NODE: &str = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1b";
const DEFERRED: &str = "_help_deferred_activation";

/// Help routes every prompt that starts with `/gobby`.
struct Help;

impl HelpRouting for Help {
    fn help_prefix(&self, prompt: &str) -> Option<String> {
        prompt.starts_with("/gobby").then(|| "/gobby".to_owned())
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

/// What the start pass saw: its event and the scope it was run in.
#[derive(Debug, Clone, PartialEq)]
struct Pass {
    event: HookEvent,
    session_id: Option<Uuid>,
    binding: Option<SessionBinding>,
    project: PassProject,
    origin: EpochScope,
}

/// A rule driver that answers every pass with `response`, stages `staged`, and records it.
struct Rules {
    response: HookResponse,
    staged: StagedEffects,
    seen: Mutex<Vec<Pass>>,
    /// Per pass: whether its tool classes make the terminal tool, then the plain tool, an
    /// operator tool.
    operators: Mutex<Vec<(bool, bool)>>,
}

impl Rules {
    fn answering(response: HookResponse) -> Arc<Self> {
        Self::staging(response, StagedEffects::default())
    }

    fn staging(response: HookResponse, staged: StagedEffects) -> Arc<Self> {
        Arc::new(Self {
            response,
            staged,
            seen: Mutex::default(),
            operators: Mutex::default(),
        })
    }

    fn seen(&self) -> Vec<Pass> {
        self.seen.lock().unwrap().clone()
    }

    fn operators(&self) -> Vec<(bool, bool)> {
        self.operators.lock().unwrap().clone()
    }
}

impl RuleDriver for Rules {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.seen.lock().unwrap().push(Pass {
            event: input.event.clone(),
            session_id: input.session_id,
            binding: input.session_binding,
            project: input.project,
            origin: input.checkout_origin,
        });
        self.operators.lock().unwrap().push((
            input.tool_classes.is_operator_tool(Some(TERMINAL_TOOL)),
            input.tool_classes.is_operator_tool(Some(PLAIN_TOOL)),
        ));
        input.admission.release();
        Box::pin(async {
            Ok(DriverOutcome {
                response: self.response.clone(),
                eager_changes: Map::new(),
                staged_effects: self.staged.clone(),
                outcome: Outcome::MatchedAllow,
                audit_records: Vec::new(),
                observed_claim_task_id: None,
            })
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::default()
    }
}

/// Every call the activation made to its webhooks and steps, in order.
#[derive(Default)]
struct Calls(Mutex<Vec<String>>);

impl Calls {
    fn push(&self, call: String) {
        self.0.lock().unwrap().push(call);
    }

    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// Webhooks that block with `block`, when given, and record each call.
struct Hooks {
    block: Option<HookResponse>,
    blocking_error: bool,
    calls: Arc<Calls>,
}

impl Webhooks for Hooks {
    fn blocking<'a>(
        &'a self,
        event: &'a HookEvent,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        self.calls
            .push(format!("webhooks.blocking {}", event.event_type.as_str()));
        Box::pin(async {
            if self.blocking_error {
                return Err(DispatchError::SeamUnavailable);
            }
            Ok(self.block.clone())
        })
    }

    fn dispatch<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        self.calls.push(format!(
            "webhooks.dispatch {} {}",
            event.event_type.as_str(),
            response.context.as_deref().unwrap_or_default()
        ));
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _timeout: Duration) -> BoxFut<'_, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Activation steps that record each call against the row they were given.
struct Steps(Arc<Calls>);

impl TranscriptRederive for Steps {
    fn rederive<'a>(
        &'a self,
        _event: &'a HookEvent,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        self.0.push(format!("transcript {}", session.id));
        Box::pin(async { Ok(Some("/fixture/transcript.jsonl".to_owned())) })
    }
}

impl MaterializedActivation for Steps {
    fn activate<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        session: &'a SessionRow,
        transcript_path: Option<&'a str>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Vec<ContextPart>, HandlerError>> {
        self.0.push(format!(
            "body {} {}",
            session.id,
            transcript_path.unwrap_or_default()
        ));
        Box::pin(async { Ok(vec![("activation".to_owned(), "body context".to_owned())]) })
    }
}

impl AgentInstructions for Steps {
    fn inject<'a>(
        &'a self,
        event: &'a HookEvent,
        session: &'a SessionRow,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.0.push(format!(
            "instructions {} {}",
            event.event_type.as_str(),
            session.id
        ));
        response.add_context([("agent".to_owned(), "agent context".to_owned())], false);
        Box::pin(async { Ok(()) })
    }
}

impl StartupClaimCommit for Steps {
    fn commit<'a>(
        &'a self,
        session: &'a SessionRow,
        _metadata: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        self.0.push(format!("claim {}", session.id));
        Box::pin(async { Ok(()) })
    }
}

struct World {
    hub: Hub,
    rules: Arc<Rules>,
    calls: Arc<Calls>,
    service: HubDeferredMaterialization,
    /// The registrations the service classifies tools by, kept alive for its slot.
    _registered: Registered,
}

/// A hub holding session `SESSION` on `machine`, its variables `variables`, and the service
/// with recording steps over `rules` and webhooks that block with `block`.
fn world(
    machine: &str,
    variables: Value,
    rules: Arc<Rules>,
    block: Option<HookResponse>,
) -> Result<World> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, machine, "grok", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&SESSION, &variables.to_string()],
    )?;
    let calls = Arc::new(Calls::default());
    let steps = Arc::new(Steps(Arc::clone(&calls)));
    let registered = Registered::new()?;
    let service = HubDeferredMaterialization {
        pool: Arc::clone(&hub.pool),
        status: Arc::new(|_| {}),
        hub_machine: uuid(HUB)?,
        rules: Arc::clone(&rules) as Arc<dyn RuleDriver>,
        tools: registered.handle(),
        webhooks: Arc::new(Hooks {
            block,
            blocking_error: false,
            calls: Arc::clone(&calls),
        }),
        help: Arc::new(Help),
        body: Arc::clone(&steps) as Arc<dyn MaterializedActivation>,
        transcript: Arc::clone(&steps) as Arc<dyn TranscriptRederive>,
        agent_instructions: Arc::clone(&steps) as Arc<dyn AgentInstructions>,
        startup_claim: steps,
    };
    Ok(World {
        hub,
        rules,
        calls,
        service,
        _registered: registered,
    })
}

impl World {
    fn variables(&self) -> Result<Value> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        let row = admin.query_one(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?;
        Ok(serde_json::from_str(&row.get::<_, String>(0))?)
    }

    /// The session's reference as Python's `Session.ref` spells it.
    fn session_ref(&self) -> Result<String> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        let row = admin.query_one(
            "SELECT seq_num FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?;
        Ok(match row.get::<_, Option<i32>>(0) {
            Some(seq) => format!("hook-execution-hub#{seq}"),
            None => SESSION.to_owned(),
        })
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// The metadata key the session binding leaves the admitted row's machine under.
const PLATFORM_SESSION_MACHINE: &str = "_platform_session_machine";

/// A delivery of `event_type` bound to the hub session, as preparation leaves it: the
/// admitted row's id and machine in metadata and the admitted project pinned. Its own
/// `machine_id` claims a value the activation never trusts.
fn event(event_type: HookEventType, data: Value) -> HookEvent {
    HookEvent {
        event_type,
        session_id: EXTERNAL.to_owned(),
        source: SessionSource::Grok,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: data.as_object().cloned().unwrap_or_default(),
        machine_id: Some(HUB.to_owned()),
        cwd: Some("/fixture/event-cwd".to_owned()),
        user_id: None,
        project_id: Some(PROJECT.to_owned()),
        task_id: None,
        workflow_id: None,
        metadata: Map::from_iter([
            ("_platform_session_id".to_owned(), json!(SESSION)),
            (PLATFORM_SESSION_MACHINE.to_owned(), json!(HUB)),
        ]),
        lifecycle: Default::default(),
    }
}

fn rule_context() -> HookResponse {
    let mut response = HookResponse::default();
    response.add_context([("rule".to_owned(), "rule context".to_owned())], false);
    response
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[test]
fn a_help_prompt_defers_startup_until_a_work_prompt() -> Result<()> {
    let world = world(HUB, json!({}), Rules::answering(rule_context()), None)?;
    let runtime = runtime()?;
    let help = || event(HookEventType::BeforeAgent, json!({"prompt": "/gobby help"}));
    let work = || {
        event(
            HookEventType::BeforeAgent,
            json!({"prompt": "fix the build"}),
        )
    };

    let deferred = runtime.block_on(world.service.activate(&mut help(), None, deadline()));
    assert_eq!(deferred, Ok(None));
    assert_eq!(world.variables()?[DEFERRED], json!(true));
    assert_eq!(world.rules.seen(), Vec::new(), "help runs no startup");
    assert_eq!(world.calls.all(), Vec::<String>::new());

    let has =
        |event: HookEvent| runtime.block_on(world.service.has_deferred_help_activation(&event));
    assert!(!has(help()), "another help prompt leaves startup deferred");
    assert!(has(work()), "a work prompt resumes the deferred startup");
    let tool = event(HookEventType::BeforeTool, json!({"tool_name": "Read"}));
    assert!(!has(tool), "only a prompt resumes it");
    Ok(())
}

#[test]
fn a_session_with_no_deferral_has_nothing_to_resume() -> Result<()> {
    let world = world(
        HUB,
        json!({DEFERRED: false}),
        Rules::answering(rule_context()),
        None,
    )?;
    let runtime = runtime()?;
    let work = event(
        HookEventType::BeforeAgent,
        json!({"prompt": "fix the build"}),
    );
    assert!(!runtime.block_on(world.service.has_deferred_help_activation(&work)));
    let mut unbound = work.clone();
    unbound.metadata.clear();
    assert!(!runtime.block_on(world.service.has_deferred_help_activation(&unbound)));
    Ok(())
}

#[test]
fn startup_runs_on_the_verified_row_and_stages_its_context() -> Result<()> {
    let world = world(
        NODE,
        json!({
            DEFERRED: true,
            "grok_pending_briefing": [{"id": "c1", "text": "stale", "message_ids": []}],
            "grok_pending_turn_context": [{"id": "c2", "text": 7}],
        }),
        Rules::answering(rule_context()),
        None,
    )?;
    let runtime = runtime()?;
    let mut delivery = event(
        HookEventType::BeforeTool,
        json!({
            "tool_name": "Read",
            "cwd": "/fixture/data-cwd",
            "transcript_path": "/fixture/reported.jsonl",
            "terminal_context": {"tty": "/dev/fixture"},
        }),
    );
    delivery
        .metadata
        .insert("_session_start_context_mode".to_owned(), json!("full"));
    delivery
        .metadata
        .insert(PLATFORM_SESSION_MACHINE.to_owned(), json!(NODE));

    let activated = runtime.block_on(world.service.activate(&mut delivery, None, deadline()));
    assert_eq!(activated, Ok(None));

    let session = uuid(SESSION)?;
    let seen = world.rules.seen();
    assert_eq!(seen.len(), 1, "one synthetic start pass");
    let pass = &seen[0];
    assert_eq!(pass.session_id, Some(session));
    assert_eq!(pass.project, PassProject::Project(uuid(PROJECT)?));
    assert_eq!(pass.origin, EpochScope::Remote(uuid(NODE)?));
    let start = &pass.event;
    assert_eq!(start.event_type, HookEventType::SessionStart);
    assert_eq!(start.session_id, EXTERNAL);
    assert_eq!(start.source, SessionSource::Grok);
    assert_eq!(start.machine_id.as_deref(), Some(NODE), "the row's machine");
    assert_eq!(
        start.project_id.as_deref(),
        Some(PROJECT),
        "the row's project"
    );
    assert_eq!(start.cwd.as_deref(), Some("/fixture/data-cwd"));
    assert_eq!(
        Value::Object(start.data.clone()),
        json!({
            "source": "startup",
            "cwd": "/fixture/data-cwd",
            "transcript_path": "/fixture/reported.jsonl",
            "terminal_context": {"tty": "/dev/fixture"},
        })
    );
    assert_eq!(
        Value::Object(start.metadata.clone()),
        json!({"_platform_session_id": SESSION, "_synthetic_session_start": true})
    );

    assert_eq!(
        world.calls.all(),
        vec![
            format!("transcript {session}"),
            format!("body {session} /fixture/transcript.jsonl"),
            "webhooks.blocking session_start".to_owned(),
            format!("instructions before_tool {session}"),
            "webhooks.dispatch session_start body context\n\nrule context\n\nagent context"
                .to_owned(),
            format!("claim {session}"),
        ]
    );
    assert_eq!(
        delivery.metadata.get("_startup_context"),
        Some(&json!([
            ["activation", "body context"],
            ["rule", "rule context"],
            ["agent", "agent context"],
        ]))
    );
    let session_ref = world.session_ref()?;
    let banner = if session_ref == SESSION {
        format!("\nGobby Session ID: {SESSION}")
    } else {
        format!("\nGobby Session ID: {session_ref} ({SESSION})")
    };
    assert_eq!(
        delivery.metadata.get("_startup_system_message"),
        Some(&json!(banner))
    );
    assert_eq!(
        delivery.metadata.get("_session_start_context_mode"),
        None,
        "the context mode is consumed"
    );
    assert_eq!(
        delivery.metadata.get(STARTUP_STAGED_EFFECTS),
        None,
        "a pass that stages nothing carries nothing"
    );

    let variables = world.variables()?;
    assert_eq!(variables[DEFERRED], json!(false));
    assert_eq!(
        variables["grok_pending_briefing"],
        json!([]),
        "stale briefing dropped"
    );
    assert_eq!(
        variables["grok_pending_turn_context"],
        json!([{"id": "c2", "text": 7}]),
        "a queue with no valid component is left as stored"
    );
    Ok(())
}

#[test]
fn deferred_activation_derives_and_persists_the_transcript() -> Result<()> {
    let mut world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        None,
    )?;
    let home = tempfile::tempdir()?;
    let transcript = home
        .path()
        .canonicalize()?
        .join(".grok/sessions/%2Ffixture%2Fdata-cwd")
        .join(EXTERNAL)
        .join("updates.jsonl");
    let parent = transcript.parent().expect("transcript directory");
    std::fs::create_dir_all(parent)?;
    std::fs::write(&transcript, b"{}\n")?;

    world.service.transcript = Arc::new(HubTranscriptRederive::new(
        Arc::clone(&world.hub.pool),
        Arc::clone(&world.service.status),
        uuid(HUB)?,
        TranscriptFolders::new(&home.path().canonicalize()?, None),
    ));
    let runtime = runtime()?;
    let mut database = connect_readwrite_without_grant(world.hub.database.url())?;
    let mut first_write = None;
    for _ in 0..2 {
        let mut delivery = event(
            HookEventType::BeforeTool,
            json!({"cwd": "/fixture/data-cwd"}),
        );
        assert_eq!(
            runtime.block_on(world.service.activate(&mut delivery, None, deadline())),
            Ok(None)
        );

        let row = database.query_one(
            "SELECT transcript_path, updated_at::text FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?;
        let stored: Option<String> = row.try_get(0)?;
        assert_eq!(
            stored.as_deref(),
            transcript.to_str(),
            "derived transcript persisted"
        );
        let wrote_at: String = row.try_get(1)?;
        if let Some(first_write) = &first_write {
            assert_eq!(
                &wrote_at, first_write,
                "unchanged path does not rewrite the row"
            );
        } else {
            first_write = Some(wrote_at);
        }
    }

    let body_call = format!("body {SESSION} {}", transcript.display());
    assert_eq!(
        world
            .calls
            .all()
            .iter()
            .filter(|call| **call == body_call)
            .count(),
        2
    );
    Ok(())
}

#[test]
fn a_prompt_activation_skips_agent_instructions_and_a_live_mode_commits_no_claim() -> Result<()> {
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        None,
    )?;
    let runtime = runtime()?;
    let mut work = event(
        HookEventType::BeforeAgent,
        json!({"prompt": "fix the build"}),
    );
    let activated = runtime.block_on(world.service.activate(&mut work, None, deadline()));
    assert_eq!(activated, Ok(None));
    let session = uuid(SESSION)?;
    assert_eq!(world.rules.seen()[0].origin, EpochScope::Local);
    assert_eq!(
        world.calls.all(),
        vec![
            format!("transcript {session}"),
            format!("body {session} /fixture/transcript.jsonl"),
            "webhooks.blocking session_start".to_owned(),
            "webhooks.dispatch session_start body context\n\nrule context".to_owned(),
        ]
    );
    assert_eq!(world.variables()?[DEFERRED], json!(false));
    Ok(())
}

#[test]
fn a_blocking_start_rule_answers_the_delivery_and_keeps_startup_deferred() -> Result<()> {
    let block = HookResponse {
        decision: HookDecision::Block,
        reason: Some("startup refused".to_owned()),
        ..HookResponse::default()
    };
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(block.clone()),
        None,
    )?;
    let runtime = runtime()?;
    let mut work = event(
        HookEventType::BeforeAgent,
        json!({"prompt": "fix the build"}),
    );
    let activated = runtime.block_on(world.service.activate(&mut work, None, deadline()));
    assert_eq!(activated, Ok(Some(block)));
    let session = uuid(SESSION)?;
    assert_eq!(
        world.calls.all(),
        vec![
            format!("transcript {session}"),
            format!("body {session} /fixture/transcript.jsonl"),
        ],
        "no webhook runs after a rule block"
    );
    assert_eq!(world.variables()?[DEFERRED], json!(true));
    assert_eq!(work.metadata.get("_startup_context"), None);
    Ok(())
}

#[test]
fn a_blocking_webhook_answers_the_delivery() -> Result<()> {
    let block = HookResponse {
        decision: HookDecision::Deny,
        reason: Some("webhook refused".to_owned()),
        ..HookResponse::default()
    };
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        Some(block.clone()),
    )?;
    let runtime = runtime()?;
    let mut work = event(
        HookEventType::BeforeAgent,
        json!({"prompt": "fix the build"}),
    );
    let activated = runtime.block_on(world.service.activate(&mut work, None, deadline()));
    assert_eq!(activated, Ok(Some(block)));
    assert_eq!(world.variables()?[DEFERRED], json!(true));
    Ok(())
}

#[test]
fn materialized_activation_binds_the_admitted_definition() -> Result<()> {
    let mut world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(HookResponse::default()),
        None,
    )?;
    let session = uuid(SESSION)?;
    let project = uuid(PROJECT)?;
    let machine = uuid(HUB)?;
    let definition = Uuid::new_v4();
    let name = "fixture-materialized-definition";
    let body = json!({
        "provider": "inherit",
        "surfaces": ["persona"],
        "prompts": {"persona": "Fixture materialized SessionStart persona."},
        "workflows": {"rule_selectors": {}},
    });
    let mut admin = connect_readwrite_without_grant(world.hub.database.url())?;
    admin.execute(
        "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
         VALUES ($1, $2, true, $3::text::jsonb, 'custom')",
        &[&definition, &name, &body.to_string()],
    )?;
    admin.execute(
        "INSERT INTO config_store (key, value) VALUES ('default_agent', $1)",
        &[&json!(name).to_string()],
    )?;
    admin.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1) ON CONFLICT DO NOTHING",
        &[&project],
    )?;
    admin.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path, total_symbols)
         VALUES ($1, $2, '/fixture/project', 1)",
        &[&machine, &project],
    )?;
    let workspace = tempfile::tempdir()?;
    world.service.body = Arc::new(HubMaterializedActivation::new(
        Arc::clone(&world.hub.pool),
        AgentWorkspaceBinding::new(workspace.path().to_owned()),
        machine,
        Arc::clone(&world.service.status),
    ));
    let mut work = event(
        HookEventType::BeforeAgent,
        json!({"prompt": "Review the fixture project."}),
    );
    work.project_id = Some(PROJECT.to_owned());
    let activated = runtime()?.block_on(world.service.activate(&mut work, None, deadline()));

    let binding = admin
        .query_opt(
            "SELECT definition_id, session_project_id
             FROM session_agent_definition_bindings WHERE session_id = $1",
            &[&session],
        )?
        .map(|row| (row.get::<_, Uuid>(0), row.get::<_, Option<Uuid>>(1)));
    assert_eq!(
        binding,
        Some((definition, Some(project))),
        "the deferred activation persists the admitted definition binding: {activated:?}"
    );
    assert_eq!(activated, Ok(None));
    let variables = world.variables()?;
    assert_eq!(variables["code_index_available"], json!(true));
    assert_eq!(variables["parent_turn_seq"], json!(0));
    let passes = world.rules.seen();
    assert_eq!(passes.len(), 1);
    assert_eq!(passes[0].event.event_type, HookEventType::SessionStart);
    assert_eq!(passes[0].session_id, Some(session));
    assert_eq!(passes[0].project, PassProject::Project(project));
    Ok(())
}

#[test]
fn session_start_definition_refuses_lost_write_authority_without_partial_activation() -> Result<()>
{
    for revoked in [false, true] {
        let world = world(
            HUB,
            json!({"_agent_type": "fixture-activation"}),
            Rules::answering(HookResponse::default()),
            None,
        )?;
        let mut admin = connect_readwrite_without_grant(world.hub.database.url())?;
        admin.batch_execute(
            r#"INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
               VALUES ('fixture-activation', 1, 'fixture');
               INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
               VALUES (gen_random_uuid(), 'fixture-activation', true,
                 '{"prompts":{"agent":"Synthetic agent."},"workflows":{"rule_selectors":{}}}',
                 'custom')"#,
        )?;
        world
            .hub
            .pool
            .rebind_fence(WriteFence::new("fixture-activation", 1));
        let root = tempfile::tempdir()?;
        let owner = SessionStartDefinitionActivation::new(
            Arc::clone(&world.hub.pool),
            AgentWorkspaceBinding::new(root.path().to_owned()),
            uuid(HUB)?,
        );
        let start = event(HookEventType::SessionStart, json!({}));
        let before = world.variables()?;
        if revoked {
            world.hub.pool.revoke_fence();
        } else {
            admin.batch_execute("UPDATE deployment_runtime SET fencing_epoch = 2")?;
        }
        let result = runtime()?.block_on(owner.reconcile(
            &start,
            uuid(SESSION)?,
            Some(uuid(PROJECT)?),
            Some(EpochScope::Local),
            deadline(),
        ));
        assert!(result.is_err(), "revoked={revoked}: {result:?}");
        assert_eq!(world.variables()?, before, "revoked={revoked}");
        let row = admin.query_one(
            "SELECT (SELECT count(*) FROM session_agent_definition_bindings WHERE session_id = $1),
                    (SELECT count(*) FROM agent_step_instances WHERE session_id = $1)",
            &[&uuid(SESSION)?],
        )?;
        assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (0, 0));
    }
    Ok(())
}

#[test]
fn an_unbound_step_refuses_before_any_startup_effect() -> Result<()> {
    let mut world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        None,
    )?;
    world.service.transcript = Arc::new(UnboundStep);
    let runtime = runtime()?;
    let mut work = event(
        HookEventType::BeforeAgent,
        json!({"prompt": "fix the build"}),
    );
    let activated = runtime.block_on(world.service.activate(&mut work, None, deadline()));
    assert_eq!(
        activated,
        Err(HandlerError::SeamUnavailable {
            message: "deferred transcript re-derive".to_owned(),
        })
    );
    assert_eq!(world.rules.seen(), Vec::new());
    assert_eq!(world.calls.all(), Vec::<String>::new());
    assert_eq!(world.variables()?[DEFERRED], json!(true));
    Ok(())
}

#[test]
fn a_session_row_the_hub_does_not_hold_is_refused() -> Result<()> {
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        None,
    )?;
    let runtime = runtime()?;
    let mut work = event(
        HookEventType::BeforeAgent,
        json!({"prompt": "fix the build"}),
    );
    work.metadata
        .insert("_platform_session_id".to_owned(), json!(Uuid::new_v4()));
    let activated = runtime.block_on(world.service.activate(&mut work, None, deadline()));
    assert!(
        matches!(activated, Err(HandlerError::Ingress { .. })),
        "{activated:?}"
    );
    assert_eq!(world.rules.seen(), Vec::new());
    assert_eq!(world.calls.all(), Vec::<String>::new());
    Ok(())
}

#[test]
fn the_start_pass_staged_effects_ride_the_delivery() -> Result<()> {
    let staged = StagedEffects {
        session_variables: Some(json!({"started": true})),
        pending_message_ids: Some(json!(["m1"])),
        ..StagedEffects::default()
    };
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::staging(rule_context(), staged.clone()),
        None,
    )?;
    let runtime = runtime()?;
    let mut work = event(
        HookEventType::BeforeAgent,
        json!({"prompt": "fix the build"}),
    );
    let activated = runtime.block_on(world.service.activate(&mut work, None, deadline()));
    assert_eq!(activated, Ok(None));
    assert_eq!(
        work.metadata.get(STARTUP_STAGED_EFFECTS),
        Some(&serde_json::to_value(&staged)?)
    );
    Ok(())
}

#[test]
fn agent_instructions_merge_with_the_start_pass_receipt() -> Result<()> {
    let pass = StagedEffects {
        session_variables: Some(json!({"started": true})),
        pending_message_ids: Some(json!(["m1"])),
        ..StagedEffects::default()
    };
    let mut world = world(
        HUB,
        json!({DEFERRED: true, "_persona_name":"fixture-persona"}),
        Rules::staging(rule_context(), pass),
        None,
    )?;
    let mut admin = connect_readwrite_without_grant(world.hub.database.url())?;
    admin.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-persona', $2::text::jsonb, true)",
        &[
            &PROJECT,
            &json!({
                "name":"fixture-persona", "surfaces":["persona"],
                "prompts":{"persona":"Fixture preamble"}, "workflows":{"rule_selectors":{}}
            })
            .to_string(),
        ],
    )?;
    world.service.agent_instructions =
        Arc::new(HubAgentInstructions::new(Arc::clone(&world.hub.pool)));
    let mut work = event(HookEventType::BeforeTool, json!({}));
    assert_eq!(
        runtime()?.block_on(world.service.activate(&mut work, None, deadline())),
        Ok(None)
    );
    assert_eq!(
        work.metadata[STARTUP_STAGED_EFFECTS],
        json!({
            "pending_message_ids":["m1"], "session_id":SESSION,
            "session_variables":{
                "started":true, "_agent_context_injected":true,
                "_agent_identity_reinject":false, "_agent_context_rehydrate_pending":false
            }
        })
    );
    assert_eq!(
        work.metadata["_startup_context"][0],
        json!(["agent_prompt", "Fixture preamble"])
    );
    assert!(!work.metadata.contains_key("_gobby_staged_effects"));
    assert!(world.variables()?.get("_agent_context_injected").is_none());
    Ok(())
}

struct UnavailableInstructions;

impl AgentInstructions for UnavailableInstructions {
    fn inject<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session: &'a SessionRow,
        _response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async {
            Err(HandlerError::SeamUnavailable {
                message: "fixture instructions unavailable".into(),
            })
        })
    }
}

#[test]
fn failed_activation_preserves_the_start_pass_receipt() -> Result<()> {
    let pass = StagedEffects {
        session_variables: Some(json!({"started":true})),
        pending_message_ids: Some(json!(["m1"])),
        ..StagedEffects::default()
    };
    let expected = serde_json::to_value(&pass)?;
    let runtime = runtime()?;
    for fail_webhook in [true, false] {
        let mut world = world(
            HUB,
            json!({DEFERRED:true}),
            Rules::staging(rule_context(), pass.clone()),
            None,
        )?;
        world.service.webhooks = Arc::new(Hooks {
            block: None,
            blocking_error: fail_webhook,
            calls: Arc::clone(&world.calls),
        });
        world.service.agent_instructions = Arc::new(UnavailableInstructions);
        let mut work = event(HookEventType::BeforeTool, json!({}));
        let result = runtime.block_on(world.service.activate(&mut work, None, deadline()));
        if fail_webhook {
            assert!(matches!(result, Err(HandlerError::Handler { .. })));
        } else {
            assert!(matches!(result, Err(HandlerError::SeamUnavailable { .. })));
        }
        assert_eq!(work.metadata.get(STARTUP_STAGED_EFFECTS), Some(&expected));
    }
    Ok(())
}

/// A deferred hub session whose activation `delivery` must not run: the delivery is not
/// resumable, activation answers nothing, and no startup, deferral or staged effect is
/// written for the header-selected row.
fn assert_platform_session_not_activated(
    variables: Value,
    delivery: impl Fn() -> HookEvent,
) -> Result<()> {
    let world = world(
        HUB,
        variables.clone(),
        Rules::answering(rule_context()),
        None,
    )?;
    assert_not_activated(&world, variables, delivery)
}

/// As [`assert_platform_session_not_activated`], on a `world` whose row the caller shaped.
fn assert_not_activated(
    world: &World,
    variables: Value,
    delivery: impl Fn() -> HookEvent,
) -> Result<()> {
    let runtime = runtime()?;
    assert!(
        !runtime.block_on(world.service.has_deferred_help_activation(&delivery())),
        "the delivery does not resume the row's deferred startup"
    );
    let mut delivery = delivery();
    let activated = runtime.block_on(world.service.activate(&mut delivery, None, deadline()));
    assert_eq!(activated, Ok(None));
    assert_eq!(world.variables()?, variables, "no deferral write");
    assert_eq!(world.rules.seen(), Vec::new(), "no startup pass");
    assert_eq!(world.calls.all(), Vec::<String>::new(), "no startup step");
    assert_eq!(delivery.metadata.get(STARTUP_STAGED_EFFECTS), None);
    Ok(())
}

fn work_prompt() -> HookEvent {
    event(
        HookEventType::BeforeAgent,
        json!({"prompt": "fix the build"}),
    )
}

fn help_prompt() -> HookEvent {
    event(HookEventType::BeforeAgent, json!({"prompt": "/gobby help"}))
}

#[test]
fn a_platform_session_selected_for_another_external_session_does_not_activate() -> Result<()> {
    // Same machine and project: the header names a deferred row whose CLI session is another.
    let other = |mut event: HookEvent| {
        event.session_id = "other-external".to_owned();
        event
    };
    assert_platform_session_not_activated(json!({DEFERRED: true}), || other(work_prompt()))?;
    assert_platform_session_not_activated(json!({}), || other(help_prompt()))
}

#[test]
fn a_platform_session_selected_by_another_source_does_not_activate() -> Result<()> {
    let claude = |mut event: HookEvent| {
        event.source = SessionSource::Claude;
        event
    };
    assert_platform_session_not_activated(json!({DEFERRED: true}), || claude(work_prompt()))?;
    assert_platform_session_not_activated(json!({}), || claude(help_prompt()))
}

#[test]
fn a_native_grok_child_binding_activates_its_platform_session() -> Result<()> {
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        None,
    )?;
    let runtime = runtime()?;
    let child = || {
        let mut event = work_prompt();
        event.session_id = "native-child-external".to_owned();
        event
            .metadata
            .insert("_native_subagent_binding".to_owned(), json!(true));
        event
    };
    assert!(runtime.block_on(world.service.has_deferred_help_activation(&child())));
    let activated = runtime.block_on(world.service.activate(&mut child(), None, deadline()));
    assert_eq!(activated, Ok(None));
    assert_eq!(world.rules.seen().len(), 1, "one synthetic start pass");
    assert_eq!(world.variables()?[DEFERRED], json!(false));
    Ok(())
}

#[test]
fn a_native_grok_child_binding_for_another_project_does_not_activate_its_platform_session()
-> Result<()> {
    assert_platform_session_not_activated(json!({DEFERRED: true}), || {
        let mut event = work_prompt();
        event.session_id = "native-child-external".to_owned();
        event.project_id = Some(Uuid::nil().to_string());
        event
            .metadata
            .insert("_native_subagent_binding".to_owned(), json!(true));
        assert_ne!(event.project_id.as_deref(), Some(PROJECT));
        event
    })
}

#[test]
fn a_platform_session_admitted_for_another_project_does_not_activate() -> Result<()> {
    let elsewhere = |mut event: HookEvent| {
        event.project_id = Some(Uuid::nil().to_string());
        event
    };
    assert_platform_session_not_activated(json!({DEFERRED: true}), || elsewhere(work_prompt()))?;
    assert_platform_session_not_activated(json!({}), || elsewhere(help_prompt()))?;
    let unpinned = |mut event: HookEvent| {
        event.project_id = None;
        event
    };
    assert_platform_session_not_activated(json!({DEFERRED: true}), || unpinned(work_prompt()))
}

#[test]
fn a_platform_session_without_its_admitted_machine_does_not_activate() -> Result<()> {
    let without = |mut event: HookEvent| {
        event.metadata.remove(PLATFORM_SESSION_MACHINE);
        event
    };
    assert_platform_session_not_activated(json!({DEFERRED: true}), || without(work_prompt()))?;
    assert_platform_session_not_activated(json!({}), || without(help_prompt()))?;
    let foreign = |mut event: HookEvent| {
        event
            .metadata
            .insert(PLATFORM_SESSION_MACHINE.to_owned(), json!(NODE));
        event
    };
    assert_platform_session_not_activated(json!({DEFERRED: true}), || foreign(work_prompt()))
}

#[test]
fn a_launch_bound_platform_session_activates_its_first_work_prompt() -> Result<()> {
    use gobby_sessions::hook_rows::{
        HookLaunchBinding, HookLaunchRowKind, HookMutationScope, HookRows,
    };
    use gobby_sessions::mutate::StatusSink;

    // A spawned seat's row starts unbound (its own id) and its SessionStart adopts the CLI's
    // session id; the first work prompt from that CLI then binds the adopted row.
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        None,
    )?;
    let mut admin = connect_readwrite_without_grant(world.hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET external_id = $1 WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    let runtime = runtime()?;
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(&world.hub.pool, &status, None, uuid(HUB)?);
    let bound = runtime.block_on(rows.bind_launch(HookLaunchBinding {
        session_id: uuid(SESSION)?,
        scope: HookMutationScope {
            machine_id: uuid(HUB)?,
            project_id: uuid(PROJECT)?,
        },
        source: "grok",
        kind: HookLaunchRowKind::Terminal,
        expected_external_id: SESSION,
        observed_external_id: EXTERNAL,
    }))?;
    assert!(bound, "the SessionStart adoption binds the launch row");

    assert!(runtime.block_on(world.service.has_deferred_help_activation(&work_prompt())));
    let activated = runtime.block_on(world.service.activate(&mut work_prompt(), None, deadline()));
    assert_eq!(activated, Ok(None));
    assert_eq!(world.rules.seen().len(), 1, "one synthetic start pass");
    assert_eq!(world.variables()?[DEFERRED], json!(false));
    Ok(())
}

#[test]
fn an_empty_external_session_id_does_not_activate_a_row_with_an_empty_external_id() -> Result<()> {
    // Same source, project and machine: an empty CLI session id names no session, even when
    // the row's stored external id is empty too.
    let empty = |mut event: HookEvent| {
        event.session_id.clear();
        event
    };
    for (variables, delivery) in [
        (json!({DEFERRED: true}), work_prompt as fn() -> HookEvent),
        (json!({}), help_prompt),
    ] {
        let world = world(
            HUB,
            variables.clone(),
            Rules::answering(rule_context()),
            None,
        )?;
        let mut admin = connect_readwrite_without_grant(world.hub.database.url())?;
        admin.execute(
            "UPDATE sessions SET external_id = '' WHERE id = $1::text::uuid",
            &[&SESSION],
        )?;
        assert_not_activated(&world, variables, || empty(delivery()))?;
    }
    Ok(())
}

// The binding names another external ID than the stored row, so a binding rebuilt from that row
// would show.
#[test]
fn deferred_activation_carries_the_delivery_binding() -> Result<()> {
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        None,
    )?;
    let admitted = SessionBinding {
        session_id: uuid(SESSION)?,
        machine_id: uuid(NODE)?,
        project_id: uuid(PROJECT)?,
        source: "grok".into(),
        external_id: "admitted-external".into(),
        agent_matches: false,
    };
    for binding in [Some(&admitted), None] {
        let mut work = event(HookEventType::BeforeTool, json!({"tool_name": "Read"}));
        let activated = runtime()?.block_on(world.service.activate(&mut work, binding, deadline()));
        assert_eq!(activated, Ok(None));
    }
    let seen: Vec<_> = world
        .rules
        .seen()
        .into_iter()
        .map(|pass| pass.binding)
        .collect();
    assert_eq!(seen, [Some(admitted), None]);
    Ok(())
}

/// The startup pass classifies tools as the registrations declare them: the terminal-control
/// tool is an operator tool and the plain tool is not.
#[test]
fn deferred_startup_reads_the_registered_tool_classes() -> Result<()> {
    let world = world(
        HUB,
        json!({DEFERRED: true}),
        Rules::answering(rule_context()),
        None,
    )?;
    let mut work = event(HookEventType::BeforeTool, json!({"tool_name": "Read"}));
    let activated = runtime()?.block_on(world.service.activate(&mut work, None, deadline()));
    assert_eq!(activated, Ok(None));
    assert_eq!(
        world.rules.operators(),
        [(true, false)],
        "the startup pass reads the registered terminal class"
    );
    Ok(())
}
