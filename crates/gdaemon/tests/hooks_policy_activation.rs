//! The session-activation reconcile runs ahead of the rule pass on session start, before
//! agent and before tool, in the hook door and the MCP gateway
//! (hooks/hook_manager.py:586, :628; mcp_proxy/services/result_handling.py:141), and fails
//! open: its failure never decides a call.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::agent_workspaces::AgentWorkspaceBinding;
use gobby_daemon::front_door::hook_runtime::policy::{
    PolicySeams, SessionActivation, adapter_execution, rule_pass,
};
use gobby_daemon::hook_preparation::{
    SessionStartDefinitionActivation, SessionStartTranscriptActivation,
};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyOutcome, PreDispatch};
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject, RuleDriver,
};
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    BLOCK_REASON, Frames, GATEWAY_TOOL, MCP_SERVER, context, run, seams, seed_rule, seed_rules,
    session_variables, tool,
};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, NODE_PROJECT, PROJECT, SESSION, uuid};

type Call = (HookEventType, Uuid, Option<Uuid>);

/// What a recorded reconcile does once it has recorded its call.
#[derive(Default)]
enum Then {
    #[default]
    Succeed,
    Fail,
    /// Never finishes.
    Stall,
    /// Merges `fixture_reconciled: true` into the session's variables in the database at
    /// this URL, as a real reconcile repairs variables the pass then reads.
    Write(String),
}

/// Each reconcile it is asked for, in order, then what `then` says.
#[derive(Default)]
struct Recording {
    calls: Mutex<Vec<Call>>,
    then: Then,
}

impl Recording {
    fn calls(&self) -> Result<Vec<Call>> {
        Ok(self
            .calls
            .lock()
            .map_err(|_| anyhow!("activation lock"))?
            .clone())
    }
}

impl SessionActivation for Recording {
    fn reconcile<'a>(
        &'a self,
        event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        _hook_scope: Option<EpochScope>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((event.event_type, session_id, project));
            }
            match &self.then {
                Then::Succeed => Ok(()),
                Then::Fail => Err(DriverError::SeamUnavailable),
                Then::Stall => std::future::pending().await,
                Then::Write(url) => {
                    let url = url.clone();
                    let written = tokio::task::spawn_blocking(move || -> Result<()> {
                        connect_readwrite_without_grant(&url)?.execute(
                            "INSERT INTO session_variables (session_id, variables)
                             VALUES ($1::text::uuid, '{\"fixture_reconciled\": true}'::jsonb)
                             ON CONFLICT (session_id) DO UPDATE
                             SET variables = session_variables.variables || EXCLUDED.variables",
                            &[&session_id.to_string()],
                        )?;
                        Ok(())
                    })
                    .await;
                    match written {
                        Ok(Ok(())) => Ok(()),
                        _ => Err(DriverError::SeamUnavailable),
                    }
                }
            }
        })
    }
}

/// The door and the gateway over a rule pass whose reconcile is `activation`.
fn passes(
    hub: &Hub,
    activation: &Arc<Recording>,
) -> Result<(AdapterExecutionPort, Arc<dyn PreDispatch>)> {
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            activation: Arc::clone(activation) as Arc<dyn SessionActivation>,
            ..seams(hub)
        },
    );
    let gateway = Arc::clone(&passes.gateway);
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let port = adapter_execution(context(hub, &frames, &worker, passes.hook)?);
    Ok((port, gateway))
}

/// A Claude hook of `name` from the hub session, with `fields` added.
fn hook(hub: &Hub, name: &str, fields: Value) -> Value {
    let mut input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": name,
    });
    if let (Some(input), Value::Object(fields)) = (input.as_object_mut(), fields) {
        input.extend(fields);
    }
    input
}

fn gateway_call(gateway: &Arc<dyn PreDispatch>) -> Result<bool> {
    Ok(gateway_answer(gateway, SESSION, Some(PROJECT), None)?.is_none())
}

/// One gateway call of `session` in `project`, answered within `budget` when given: `None`
/// when allowed, else the deny.
fn gateway_answer(
    gateway: &Arc<dyn PreDispatch>,
    session: &str,
    project: Option<&str>,
    budget: Option<Duration>,
) -> Result<Option<Value>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: GATEWAY_TOOL.to_owned(),
        arguments: Map::new(),
    };
    let caller = CallContext::new(session, project.map(str::to_owned));
    if let Some(budget) = budget {
        caller
            .policy_not_after
            .set(tokio::time::Instant::now() + budget)
            .map_err(|_| anyhow!("the policy deadline is unset"))?;
    }
    match runtime.block_on(gateway.before(&caller, &call)) {
        Ok(PolicyOutcome::Allow) => Ok(None),
        Ok(PolicyOutcome::Deny(deny)) => Ok(Some(deny)),
        other => Err(anyhow!("the gateway call answered {other:?}")),
    }
}

/// Session start, before agent and before tool reconcile their bound session ahead of the
/// pass; an after-tool hook does not; the gateway reconciles its caller's session.
#[test]
fn activation_reconciles_ahead_of_each_activating_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let activation = Arc::new(Recording::default());
    let (port, gateway) = passes(&hub, &activation)?;

    let deliveries = [
        (
            "session-start",
            hook(&hub, "SessionStart", json!({"source": "startup"})),
        ),
        (
            "user-prompt-submit",
            hook(&hub, "UserPromptSubmit", json!({"prompt": "hello"})),
        ),
        ("pre-tool-use", tool("Glob", &hub)),
        (
            "post-tool-use",
            hook(
                &hub,
                "PostToolUse",
                json!({"tool_name": "Glob", "tool_input": {"pattern": "*.md"},
                       "tool_response": "README.md"}),
            ),
        ),
    ];
    for (hook_type, input) in deliveries {
        run(
            &port,
            &Delivery::claude(hook_type, EpochScope::Local, input).header(SESSION),
        )?
        .map_err(|error| anyhow!("the {hook_type} delivery failed: {error:?}"))?;
    }
    ensure!(gateway_call(&gateway)?, "the gateway call is allowed");

    let session = uuid(SESSION)?;
    let project = Some(uuid(PROJECT)?);
    assert_eq!(
        activation.calls()?,
        vec![
            (HookEventType::SessionStart, session, project),
            (HookEventType::BeforeAgent, session, project),
            (HookEventType::BeforeTool, session, project),
            (HookEventType::BeforeTool, session, project),
        ],
        "session start, before agent, before tool and the gateway call reconcile; after tool does not"
    );
    Ok(())
}

/// A failing reconcile is called and then passed over: the pass still allows, writes and
/// blocks exactly as the rules say, in the door and the gateway.
#[test]
fn a_failed_activation_never_decides_the_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rules(&hub)?;
    seed_rule(
        &hub,
        "fixture-policy-block-gateway",
        20,
        json!({"event": "before_tool", "effects": [{
            "type": "block",
            "mcp_tools": [format!("{MCP_SERVER}:{GATEWAY_TOOL}")],
            "reason": BLOCK_REASON,
        }]}),
    )?;
    let activation = Arc::new(Recording {
        then: Then::Fail,
        ..Recording::default()
    });
    let (port, gateway) = passes(&hub, &activation)?;
    let decide = |name: &str| -> Result<Option<Value>> {
        let outcome = run(
            &port,
            &Delivery::claude("pre-tool-use", EpochScope::Local, tool(name, &hub)).header(SESSION),
        )?
        .map_err(|error| anyhow!("the {name} delivery failed: {error:?}"))?;
        ensure!(outcome.evaluated, "the pass evaluated the {name} call");
        Ok(outcome
            .response
            .get("hookSpecificOutput")
            .and_then(|output| output.get("permissionDecision"))
            .cloned())
    };

    let glob = decide("Glob")?;
    ensure!(
        glob != Some(json!("deny")),
        "the Glob call is not denied: {glob:?}"
    );
    assert_eq!(
        session_variables(&hub)?.get("fixture_composed"),
        Some(&json!(true)),
        "the pass wrote its variables after the failed reconcile"
    );
    assert_eq!(
        decide("Read")?,
        Some(json!("deny")),
        "the rule still blocks Read"
    );
    ensure!(
        !gateway_call(&gateway)?,
        "the rule still blocks the gateway call"
    );
    assert_eq!(
        activation.calls()?.len(),
        3,
        "each of the three passes called the failing reconcile first"
    );
    Ok(())
}

/// The pass reads what the reconcile wrote, so the reconcile ran before evaluation: a rule
/// that blocks only once the reconcile's variable is set blocks the first door call and the
/// first gateway call.
#[test]
fn the_rule_pass_reads_what_the_reconcile_wrote() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let reconciled = |block: Value| {
        json!({"event": "before_tool", "when": "variables.get('fixture_reconciled')",
               "effects": [block]})
    };
    seed_rule(
        &hub,
        "fixture-policy-block-reconciled-tool",
        20,
        reconciled(json!({"type": "block", "tools": ["Glob"], "reason": BLOCK_REASON})),
    )?;
    seed_rule(
        &hub,
        "fixture-policy-block-reconciled-gateway",
        20,
        reconciled(json!({
            "type": "block",
            "mcp_tools": [format!("{MCP_SERVER}:{GATEWAY_TOOL}")],
            "reason": BLOCK_REASON,
        })),
    )?;
    let activation = Arc::new(Recording {
        then: Then::Write(hub.database.url().to_owned()),
        ..Recording::default()
    });
    let (port, gateway) = passes(&hub, &activation)?;

    let outcome = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION),
    )?
    .map_err(|error| anyhow!("the Glob delivery failed: {error:?}"))?;
    assert_eq!(
        outcome
            .response
            .get("hookSpecificOutput")
            .and_then(|output| output.get("permissionDecision")),
        Some(&json!("deny")),
        "the door's pass saw the reconciled variable: {:?}",
        outcome.response
    );
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE session_variables SET variables = variables - 'fixture_reconciled'
         WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    ensure!(
        !gateway_call(&gateway)?,
        "the gateway's pass saw the variable its reconcile wrote again"
    );
    assert_eq!(activation.calls()?.len(), 2);
    Ok(())
}

/// A reconcile that never finishes spends only its share of the budget: the door and the
/// gateway still deliver the rule's block well inside a short deadline.
#[test]
fn a_stalled_activation_cannot_starve_the_decision() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rules(&hub)?;
    seed_rule(
        &hub,
        "fixture-policy-block-gateway",
        20,
        json!({"event": "before_tool", "effects": [{
            "type": "block",
            "mcp_tools": [format!("{MCP_SERVER}:{GATEWAY_TOOL}")],
            "reason": BLOCK_REASON,
        }]}),
    )?;
    let activation = Arc::new(Recording {
        then: Then::Stall,
        ..Recording::default()
    });
    let (port, gateway) = passes(&hub, &activation)?;
    let budget = Duration::from_secs(8);

    let outcome = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Read", &hub))
            .header(SESSION)
            .deadline(Instant::now() + budget),
    )?
    .map_err(|error| anyhow!("the Read delivery failed: {error:?}"))?;
    let output = outcome
        .response
        .get("hookSpecificOutput")
        .ok_or_else(|| anyhow!("the Read answer carries no hook output"))?;
    assert_eq!(output["permissionDecision"], json!("deny"));
    ensure!(
        output["permissionDecisionReason"]
            .as_str()
            .is_some_and(|reason| reason.contains(BLOCK_REASON)),
        "the rule itself blocks Read, not a failed pass: {output}"
    );
    let deny = gateway_answer(&gateway, SESSION, Some(PROJECT), Some(budget))?
        .ok_or_else(|| anyhow!("the gateway call was allowed"))?;
    ensure!(
        deny.to_string().contains(BLOCK_REASON),
        "the rule itself blocks the gateway call, not a failed pass: {deny}"
    );
    assert_eq!(
        activation.calls()?.len(),
        2,
        "both passes called the stalled reconcile first"
    );
    Ok(())
}

/// The reconcile writes, so it runs only for a stored session within its own project: a
/// hook naming another project, a gateway caller naming another project and a gateway call
/// of an unknown session are each still decided, with no reconcile.
#[test]
fn a_mismatched_binding_gets_no_reconcile() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let activation = Arc::new(Recording::default());
    let (port, gateway) = passes(&hub, &activation)?;

    let mut input = tool("Glob", &hub);
    if let Some(input) = input.as_object_mut() {
        input.insert("project_id".to_owned(), json!(NODE_PROJECT));
    }
    let outcome = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, input).header(SESSION),
    )?
    .map_err(|error| anyhow!("the other-project delivery failed: {error:?}"))?;
    ensure!(outcome.evaluated, "the other-project hook is still decided");
    // The header row is proven on its id and the hub machine, so the pass runs in the row's own
    // project and reconciles that stored pair (session_lookup.py:141-153).
    let stored = vec![(
        HookEventType::BeforeTool,
        uuid(SESSION)?,
        Some(uuid(PROJECT)?),
    )];
    assert_eq!(
        activation.calls()?,
        stored,
        "the hook reconciles its stored pair"
    );
    gateway_answer(&gateway, SESSION, Some(NODE_PROJECT), None)?;
    gateway_answer(
        &gateway,
        "99999999-8888-4777-8666-555555555555",
        Some(PROJECT),
        None,
    )?;
    assert_eq!(
        activation.calls()?,
        stored,
        "no gateway reconcile runs without the stored session and project pair"
    );
    Ok(())
}

struct TranscriptAtRuleEntry {
    driver: Arc<dyn RuleDriver>,
    pool: Arc<Pool>,
    session: Uuid,
    seen: Mutex<Option<RuleEntry>>,
}

struct RuleEntry {
    event: HookEventType,
    session: Option<Uuid>,
    project: PassProject,
    transcript: Option<String>,
}

impl RuleDriver for TranscriptAtRuleEntry {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let row = client
                .query_one(
                    "SELECT transcript_path FROM sessions WHERE id = $1",
                    &[&self.session],
                )
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            let transcript = row.try_get(0).map_err(|_| DriverError::SeamUnavailable)?;
            *self.seen.lock().map_err(|_| DriverError::SeamUnavailable)? = Some(RuleEntry {
                event: input.event.event_type,
                session: input.session_id,
                project: input.project,
                transcript,
            });
            drop(client);
            self.driver.evaluate(input).await
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.driver.outcome_snapshot()
    }
}

/// The reported rollout lives under the fixture home's configured Codex root, or beside it.
fn session_start_transcript_fixture(under_codex_root: bool, expect_repair: bool) -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let thread = Uuid::new_v4().to_string();
    hub.session(SESSION, &thread, HUB, "codex", PROJECT)?;
    let transcript = if under_codex_root {
        hub.home.join(".codex/sessions/2026/12/17/rollout.jsonl")
    } else {
        hub.home.join("rollout.jsonl")
    };
    std::fs::create_dir_all(
        transcript
            .parent()
            .ok_or_else(|| anyhow!("the rollout has a folder"))?,
    )?;
    std::fs::write(
        &transcript,
        json!({"type": "session_meta", "payload": {"id": thread, "originator": "codex-tui"}})
            .to_string(),
    )?;
    let mut pass = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            activation: Arc::new(SessionStartTranscriptActivation::new(
                Arc::clone(&hub.pool),
                Arc::new(|_| {}),
                Arc::new(SessionCoordinator::default()),
                uuid(HUB)?,
                Some(TranscriptFolders::new(&hub.home, None)),
            )),
            ..seams(&hub)
        },
    )
    .hook;
    let observer = Arc::new(TranscriptAtRuleEntry {
        driver: Arc::clone(&pass.driver),
        pool: Arc::clone(&hub.pool),
        session: uuid(SESSION)?,
        seen: Mutex::new(None),
    });
    pass.driver = Arc::clone(&observer) as Arc<dyn RuleDriver>;
    let context = context(&hub, &Arc::new(Frames::default()), &Arc::default(), pass)?;
    let delivery = Delivery::claude(
        "SessionStart",
        EpochScope::Local,
        json!({"session_id": thread, "source": "startup", "cwd": hub.project_dir,
            "machine_id": HUB, "project_id": PROJECT, "transcript_path": transcript}),
    )
    .source("codex")
    .header(SESSION);
    run(&adapter_execution(context), &delivery)?
        .map_err(|error| anyhow!("the SessionStart delivery failed: {error:?}"))?;
    let entry = observer
        .seen
        .lock()
        .map_err(|_| anyhow!("read at rule entry failed"))?
        .take()
        .ok_or_else(|| anyhow!("the SessionStart did not reach the rule pass"))?;
    assert_eq!(entry.event, HookEventType::SessionStart);
    assert_eq!(entry.session, Some(uuid(SESSION)?));
    assert_eq!(entry.project, PassProject::Project(uuid(PROJECT)?));
    let expected = expect_repair.then(|| transcript.to_string_lossy().into_owned());
    assert_eq!(
        entry.transcript, expected,
        "durable transcript path at rule entry"
    );
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let stored: Option<String> = admin
        .query_one(
            "SELECT transcript_path FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?
        .try_get(0)?;
    assert_eq!(stored, expected, "durable transcript path after the pass");
    Ok(())
}

#[test]
fn dormant_session_start_repairs_transcript_before_rules() -> Result<()> {
    session_start_transcript_fixture(true, true)
}

#[test]
fn dormant_session_start_leaves_out_of_root_codex_transcript_unwritten() -> Result<()> {
    session_start_transcript_fixture(false, false)
}

#[test]
fn dormant_session_start_persists_only_the_admitted_definition_binding() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let session_id = uuid(SESSION)?;
    let project_id = uuid(PROJECT)?;
    let definition_id = Uuid::new_v4();
    let agent = "fixture-session-start-definition";
    let definition = json!({
        "provider": "inherit",
        "surfaces": ["persona"],
        "prompts": {"persona": "Fixture SessionStart persona."},
        "workflows": {"rule_selectors": {"include": []}},
    });
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET seq_num = 9 WHERE id = $1",
        &[&session_id],
    )?;
    admin.execute(
        "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
         VALUES ($1, $2, true, $3, 'custom')",
        &[&definition_id, &agent, &definition],
    )?;
    admin.execute(
        "INSERT INTO config_store (key, value) VALUES ('default_agent', $1)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[&json!(agent).to_string()],
    )?;
    let pass = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            activation: Arc::new(SessionStartDefinitionActivation::new(
                Arc::clone(&hub.pool),
                AgentWorkspaceBinding::new(hub.home.join("activation-workspaces")),
                uuid(HUB)?,
            )),
            ..seams(&hub)
        },
    )
    .hook;
    let context = context(&hub, &Arc::new(Frames::default()), &Arc::default(), pass)?;
    let port = adapter_execution(context);
    let deliver = |project| -> Result<()> {
        let input = hook(
            &hub,
            "SessionStart",
            json!({"source": "startup", "project_id": project}),
        );
        run(
            &port,
            &Delivery::claude("session-start", EpochScope::Local, input).header(SESSION),
        )?
        .map_err(|error| anyhow!("the SessionStart delivery failed: {error:?}"))?;
        Ok(())
    };
    let read_binding = |admin: &mut postgres::Client| -> Result<_> {
        let row = admin.query_opt(
            "SELECT definition_id, session_project_id, xmin::text
             FROM session_agent_definition_bindings WHERE session_id = $1",
            &[&session_id],
        )?;
        row.map(|row| {
            Ok((
                row.try_get::<_, Uuid>(0)?,
                row.try_get::<_, Option<Uuid>>(1)?,
                row.try_get::<_, String>(2)?,
            ))
        })
        .transpose()
    };

    // The header row is proven on its id and the hub machine, so a payload naming another
    // project still runs in the row's own project and binds only that admitted pair
    // (session_lookup.py:141-153); nothing is written for the payload's project.
    deliver(NODE_PROJECT)?;
    let first = read_binding(&mut admin)?.expect("admitted SessionStart must write its binding");
    assert_eq!((first.0, first.1), (definition_id, Some(project_id)));
    deliver(PROJECT)?;
    assert_eq!(
        read_binding(&mut admin)?,
        Some(first),
        "same binding row version after replay"
    );
    Ok(())
}
