use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use axum::http::{Request, request::Parts};
use gobby_core::admission::{self, Admission};
use gobby_core::api_key_format;
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::{family, open_database, pool_for, seed_api_key};
use crate::front_door::FrontDoorState;
use crate::front_door::admission::{agent::HubAgentAuthority, attach};
use crate::front_door::auth::{AuthState, PostgresKeyResolver};
use crate::front_door::health::BackendState;
use crate::lifecycle::worker_ops::{
    WorkerOps,
    tests::{Answer, rig},
};
use crate::mcp::authority::{AuthorizedScope, EffectAuthority, bound_session};
use crate::mcp::caller_sessions::HubCallerSessions;
use crate::mcp::cancel::{CallEntry, Registry, RestEntryCall, Upstream};
use crate::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};
use crate::mcp::intercept::{CallerSessions, NativeTools};
use crate::mcp::preflight::{Served, pass_runs};
use crate::mcp::proxy_backend::RestForm;
use crate::mcp::rest_shapes;
use crate::mcp::routing::{Backend, BackendTable, ToolKey};

const CORPUS_MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const PILOT_NS: Uuid = Uuid::from_u128(0x5d1e0c6a_2b47_4f0e_9a3c_7e1f2d4b6a80);
const TOOLS: [&str; 4] = [
    "capture_output",
    "send_keys",
    "send_wake",
    "terminate_terminal",
];

#[derive(Deserialize)]
struct Case {
    name: String,
    credential: String,
    invocation: Invocation,
    #[serde(default)]
    seed: Vec<Seed>,
    #[serde(default)]
    mask: Vec<String>,
    response: Value,
}

#[derive(Deserialize)]
struct Invocation {
    server: String,
    tool: String,
    arguments: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Seed {
    Project {},
    Principal {
        kind: String,
        label: String,
        agent: String,
    },
    Sql(String),
}

struct Seeded {
    project: String,
    sessions: BTreeMap<String, String>,
    target_guarded: bool,
}

fn case_seeds(client: &mut postgres::Client, corpus: &Path, case: &Case) -> Result<Seeded> {
    let project = Uuid::new_v5(&PILOT_NS, case.name.as_bytes()).to_string();
    let mut sessions = BTreeMap::new();
    let mut target_guarded = false;
    for seed in &case.seed {
        match seed {
            Seed::Project {} => {
                client.execute(
                    "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
                    &[&project, &case.name],
                )?;
            }
            Seed::Principal { kind, label, agent } => {
                ensure!(kind == "session", "unsupported replay principal {kind}");
                let external = format!("{}/{label}", case.name);
                let id = Uuid::new_v4().to_string();
                client.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
                     SELECT $1::text::uuid, $2, $3::text::uuid, 'claude', $4::text::uuid,
                            'active', COALESCE(MAX(seq_num), 0) + 1 FROM sessions
                     WHERE project_id = $4::text::uuid",
                    &[&id, &external, &CORPUS_MACHINE, &project],
                )?;
                client.execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2::text::jsonb)",
                    &[&id, &json!({"_agent_type": agent}).to_string()],
                )?;
                target_guarded |= label == "target" && agent == "synthetic-wake-guarded";
                ensure!(
                    sessions.insert(label.clone(), id).is_none(),
                    "duplicate principal {label}"
                );
            }
            Seed::Sql(file) => {
                ensure!(
                    file == &format!("{}.sql", case.name),
                    "unknown SQL seed {file}"
                );
                client.batch_execute(&std::fs::read_to_string(corpus.join("seeds").join(file))?)?;
            }
        }
    }
    Ok(Seeded {
        project,
        sessions,
        target_guarded,
    })
}

fn arguments(case: &Invocation, seeded: &Seeded) -> Result<Map<String, Value>> {
    let mut arguments = case.arguments.clone();
    for value in arguments.values_mut() {
        if let Some(label) = value
            .as_str()
            .and_then(|value| value.strip_prefix("@session_id:"))
            .and_then(|value| value.strip_suffix('@'))
        {
            *value = json!(
                seeded
                    .sessions
                    .get(label)
                    .with_context(|| format!("unknown session label {label}"))?
            );
        }
    }
    Ok(arguments)
}

async fn replay_context(
    case: &Case,
    seeded: &Seeded,
    key: &str,
    pool: Arc<Pool>,
) -> Result<(Parts, CallContext)> {
    let home = tempfile::tempdir()?;
    let auth = AuthState::new(
        "terminal-replay-proof".into(),
        Some(Arc::new(PostgresKeyResolver::new(Arc::clone(&pool)))),
        home.path().join("bootstrap.yaml"),
    )?;
    let state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, Arc::new(auth))
        .with_credential_home(home.path().to_owned())
        .with_agent_authority(Arc::new(HubAgentAuthority::new(Arc::clone(&pool))));
    let mut request = Request::post(format!(
        "/api/mcp/{}/tools/{}",
        case.invocation.server, case.invocation.tool
    ));
    let token = match case.credential.as_str() {
        "operator" => key.to_owned(),
        "session:caller" => {
            let signer = [13; 32];
            write_capability_signing_key(home.path(), &signer)?;
            let caller = seeded
                .sessions
                .get("caller")
                .context("caller seed missing")?;
            request = request
                .header("x-gobby-session-id", caller)
                .header("x-gobby-project-id", &seeded.project);
            let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())?;
            mint_agent_token(
                &signer,
                &AgentTokenClaims {
                    session_id: caller,
                    project_id: &seeded.project,
                    machine_id: CORPUS_MACHINE,
                    iat: now - 1,
                    exp: now + 300,
                    agent_run_id: None,
                    managed_execution_id: None,
                    kind: Some("session"),
                },
            )
        }
        name => return Err(anyhow!("unsupported replay credential {name}")),
    };
    let mut request = request
        .header("authorization", format!("Bearer {token}"))
        .body(axum::body::Body::empty())?;
    state
        .auth
        .authenticate(&mut request)
        .await
        .map_err(|r| anyhow!("authentication returned {}", r.status()))?;
    ensure!(
        attach(&state, &mut request).await.is_none(),
        "credential refused"
    );
    let (parts, _) = request.into_parts();
    let Admission::Admitted(caller) = admission::of(&parts) else {
        return Err(anyhow!("credential not admitted"));
    };
    let context = if let Some(session) = bound_session(caller) {
        ensure!(
            case.credential == "session:caller",
            "operator credential bound to a session"
        );
        ensure!(
            seeded
                .sessions
                .get("caller")
                .is_some_and(|id| id == session)
        );
        let context = HubCallerSessions::new(pool)
            .resolve(&parts, session, None)
            .await
            .context("effective session did not resolve")?;
        ensure!(
            context.effect_authority.is_some(),
            "no verified session authority"
        );
        context
    } else {
        ensure!(
            case.credential == "operator",
            "session credential lost its binding"
        );
        let authority = EffectAuthority::from_verified(&parts, &pool)
            .await
            .map_err(|error| anyhow!("operator effect authority refused: {error:?}"))?;
        let context = CallContext::new(String::new(), None).with_authority(authority.clone());
        ensure!(
            context
                .authorized_scope
                .set(AuthorizedScope::new(authority, None, None, None))
                .is_ok()
        );
        context
    };
    Ok((parts, context))
}

struct ReplayPolicy;

impl PreDispatch for ReplayPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

impl Upstream for ReplayPolicy {
    fn send<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        Box::pin(async { panic!("the native replay invoked its upstream") })
    }
}

fn scripted_effects(case: &Case, seeded: &Seeded) -> Vec<Answer> {
    // Worker edges implied by the recorded seeds. No final tool responses are scripted here.
    let mut effects = Vec::new();
    let bound_target = case.credential == "session:caller"
        && case
            .invocation
            .arguments
            .get("session_id")
            .and_then(Value::as_str)
            == Some("@session_id:target@");
    // terminal_gap_wake_no_terminal admits the target; terminal_gap_wake_not_admitted's
    // guarded target is withheld.
    if bound_target && case.invocation.tool == "send_wake" {
        let withheld = seeded
            .sessions
            .get("target")
            .filter(|_| seeded.target_guarded)
            .into_iter()
            .collect::<Vec<_>>();
        effects.push(Answer::Reply(
            json!({"_type": "RecipientPolicy", "withheld": withheld}),
        ));
    }
    // terminal_gap_keys_no_terminal and terminal_gap_wake_no_terminal: the gate finds no
    // live terminal. terminal_gap_keys_speed_command refuses before the gate.
    if bound_target
        && !seeded.target_guarded
        && !case
            .invocation
            .arguments
            .get("keys")
            .and_then(Value::as_str)
            .is_some_and(|keys| keys.trim().eq_ignore_ascii_case("/fast"))
    {
        effects.push(Answer::Reply(json!({"_type": "SendKeysRefusal", "code": "send_keys_no_live_terminal",
            "message": "send_keys refused: the target has no live terminal. Use gobby-agents:send_message for cross-session communication.", "recovery": null})));
    }
    // terminal_gap_terminate_seeded_live: the worker kills the seeded live terminal.
    if case.invocation.tool == "terminate_terminal" && case.seed.iter().any(|seed| matches!(seed, Seed::Sql(file) if file == "terminal_gap_terminate_seeded_live.sql")) {
        effects.push(Answer::Reply(json!({"killed": true, "error": null})));
    }
    effects
}

fn replay_case(corpus: &Path, case: &Case, served: Served) -> Result<Option<Value>> {
    let Some(run) = open_database()? else {
        return Ok(None);
    };
    let mut client = connect_readwrite_without_grant(run.url())?;
    let key = api_key_format::generate();
    seed_api_key(&mut client, &key, CORPUS_MACHINE)?;
    let seeded = case_seeds(&mut client, corpus, case)?;
    drop(client);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = pool_for(&run)?;
        let (inbound, context) = replay_context(case, &seeded, &key, Arc::clone(&pool)).await?;
        let answers = scripted_effects(case, &seeded);
        let script = rig(answers);
        let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
        let registry = ToolRegistry::new(vec![family(
            Arc::clone(&pool),
            ops,
            crate::terminal_tools::TerminalTranscripts::default(),
            None,
        )])?;
        let policy = Arc::new(ReplayPolicy);
        let (server, tool) = (&case.invocation.server, &case.invocation.tool);
        let table = BackendTable::new(
            [(ToolKey::new(server, tool), Backend::Native)],
            Some(policy.clone()),
        )?;
        let tools = Arc::new(NativeTools::new(
            registry,
            table,
            Arc::new(HubCallerSessions::new(pool)),
        ));
        let entry = CallEntry::new(tools, Arc::new(Registry::new()), policy);
        let call = CanonicalCall {
            server: server.clone(),
            tool: tool.clone(),
            arguments: arguments(&case.invocation, &seeded)?,
        };
        let body = Value::Object(call.arguments.clone());
        let Admission::Admitted(caller) = admission::of(&inbound) else {
            return Err(anyhow!("caller lost admission"));
        };
        let answer = entry
            .call_rest(RestEntryCall {
                inbound: &inbound,
                scope: None,
                call_id: None,
                context,
                served,
                pass_runs: pass_runs(served, false, caller),
                offload: true,
                cli_internal: false,
                intent: None,
                timeout: None,
                body: &body,
                caller_server: call.server.clone(),
                call,
            })
            .await;
        ensure!(
            answer.form == RestForm::Plain,
            "unexpected REST answer form: {:?}",
            answer.form
        );
        // The REST route shapes Native Plain results after CallEntry.
        let mut response = rest_shapes::shape(answer.result, false);
        for mask in &case.mask {
            ensure!(
                mask == "/response/idempotency_key",
                "unsupported replay mask {mask}"
            );
            if let Some(value) = response
                .get_mut("idempotency_key")
                .filter(|value| value.is_string())
            {
                *value = json!("@mask@");
            }
        }
        Ok(Some(response))
    })
}

#[test]
fn recorded_terminal_tools_replay_through_native_registry() -> Result<()> {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3");
    let mut cases = Vec::new();
    for entry in std::fs::read_dir(&corpus)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let selected = ["capture", "keys", "wake", "terminate"]
            .iter()
            .any(|prefix| name.starts_with(&format!("terminal_gap_{prefix}_")));
        if selected
            && path
                .extension()
                .is_some_and(|extension| extension == "json")
        {
            let case = serde_json::from_slice::<Case>(&std::fs::read(&path)?)?;
            ensure!(
                path.file_stem()
                    .is_some_and(|stem| stem == case.name.as_str()),
                "record name {} disagrees with {}",
                case.name,
                path.display()
            );
            cases.push(case);
        }
    }
    cases.sort_by(|left, right| left.name.cmp(&right.name));
    assert_eq!(cases.len(), 19);
    let mut mismatches = Vec::new();
    for case in cases {
        ensure!(
            TOOLS.contains(&case.invocation.tool.as_str()),
            "unexpected tool in {}",
            case.name
        );
        let Some(actual) =
            replay_case(&corpus, &case, Served::RestPerTool).with_context(|| case.name.clone())?
        else {
            return Ok(());
        };
        if actual != case.response {
            mismatches.push((case.name, actual, case.response));
        }
    }
    assert!(
        mismatches.is_empty(),
        "native replay differed: {mismatches:#?}"
    );
    Ok(())
}

#[test]
fn rest_call_wraps_the_normalized_terminal_success() -> Result<()> {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3");
    let case: Case = serde_json::from_str(&std::fs::read_to_string(
        corpus.join("terminal_gap_terminate_seeded_live.json"),
    )?)?;
    let Some(actual) = replay_case(&corpus, &case, Served::RestCall)? else {
        return Ok(());
    };
    assert_eq!(actual, case.response);
    Ok(())
}
