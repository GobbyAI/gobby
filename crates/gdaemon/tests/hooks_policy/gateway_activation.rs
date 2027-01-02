//! RED 5279 (COORD condition 1): the gateway's rule pass runs the same session activation as
//! the hook door (result_handling.py:139-149). A gateway call for a stored session missing its
//! activation activates it through the activation production's `hook_extensions` composes.
//! The repair writes under the stored row's machine, so only a verified agent authority naming
//! that row's session, project and machine scopes it; any other call leaves the row alone.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use axum::http::{HeaderMap, HeaderValue, Request};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_core::family::{ConfigEpoch, Extensions, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::hook_runtime::gateway_slot::gateway;
use gobby_daemon::front_door::hook_runtime::hook_extensions::{
    HookExtensionInputs, hook_extensions,
};
use gobby_daemon::front_door::hook_runtime::observer_host::ObserverHost;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::mcp::authority::EffectAuthority;
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyError};
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_ingress::family::HOOKS_FAMILY;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use serde_json::{Map, Value};

use super::run_successor::{self, Break, run_claims};
use crate::hook_execution::{EXTERNAL, HUB, Hub, NODE, PROJECT, SESSION, uuid};

const DEPLOYMENT: &str = "26898000-0000-4000-8000-0000000000f2";
/// A machine other than the stored row's.
const OTHER_MACHINE: &str = "26898000-0000-4000-8000-0000000000f3";
/// The variable a completed activation sets (session_activation.py).
const ACTIVATED: &str = "_session_activation_completed";
/// The bound on one gateway pass.
const WAIT: Duration = Duration::from_secs(10);

/// A hub whose serve pool holds the write fence, as production's does, with a stored session
/// on `machine` that was never activated.
pub(super) fn armed_hub(machine: &str) -> Result<Hub> {
    let mut hub = Hub::new(Some(HUB))?;
    let pool = Pool::build(
        hub.database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-gateway-activation-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    hub.replace_pool(pool.with_fence(WriteFence::new(DEPLOYMENT, 1)));
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('{DEPLOYMENT}', 1, 'synthetic')"
    ))?;
    hub.session(SESSION, EXTERNAL, machine, "claude", PROJECT)?;
    // With no default agent configured the default-agent activation is held
    // (`definition_unavailable`) and only the baseline is written, with no [`ACTIVATED`] mark;
    // `"none"` answers unbound and lets the reconcile finish.
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(
        r#"INSERT INTO config_store (key, value) VALUES ('default_agent', '"none"')"#,
    )?;
    Ok(hub)
}

pub(super) fn variables(hub: &Hub) -> Result<Value> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let row = admin.query_opt(
        "SELECT variables FROM session_variables WHERE session_id::text = $1",
        &[&SESSION],
    )?;
    Ok(row.map_or(Value::Null, |row| row.get(0)))
}

/// The verified authority of a session bearer for [`SESSION`] in [`PROJECT`] whose claims
/// name `machine`, built as admission builds one.
pub(super) async fn session_bearer(hub: &Hub, machine: &str) -> Result<EffectAuthority> {
    verified(
        hub,
        AgentClaims {
            kind: SESSION_TOKEN_KIND.to_owned(),
            session_id: SESSION.to_owned(),
            project_id: PROJECT.to_owned(),
            machine_id: machine.to_owned(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        },
    )
    .await
}

/// The verified authority of a bearer carrying `claims`, built as admission builds one.
async fn verified(hub: &Hub, claims: AgentClaims) -> Result<EffectAuthority> {
    let (mut parts, ()) = Request::new(()).into_parts();
    parts
        .extensions
        .insert(Admission::Admitted(Caller::Agent(claims)));
    parts.extensions.insert(VerifiedCredential::Bearer {
        authorization: HeaderValue::from_static("Bearer fixture-session-token"),
        bound: HeaderMap::new(),
    });
    EffectAuthority::from_verified(&parts, &hub.pool)
        .await
        .map_err(|error| anyhow!("verify the fixture bearer: {error:?}"))
}

/// One gateway call for [`SESSION`], stored on `stored`, through serve's Native gateway,
/// filled by production's `hook_extensions`, under the session bearer naming `bearer` (or no
/// authority). Returns the stored session's activation mark afterwards.
fn gateway_call(stored: &str, bearer: Option<&str>) -> Result<Value> {
    let (answer, variables) =
        gateway_call_as(stored, bearer.map_or(Bearer::None, Bearer::Session))?;
    ensure!(answer.is_ok(), "the gateway still answers, got {answer:?}");
    Ok(variables[ACTIVATED].clone())
}

/// A key only the repair writes. It writes this one even when the agent activation is held, so
/// its absence shows that no repair ran at all.
const REPAIR_BASELINE: &str = "session_edited_files";

/// The block lists, which an activation stores with its [`ACTIVATED`] mark.
const BLOCK_LISTS: [&str; 2] = ["_agent_blocked_tools", "_agent_blocked_mcp_tools"];

/// Who a gateway call runs under.
#[derive(Clone, Copy)]
enum Bearer<'a> {
    /// No verified authority.
    None,
    /// A session bearer for [`SESSION`] whose claims name this machine.
    Session(&'a str),
    /// A run token of the session [`SESSION`] succeeded, with this lineage break.
    Run(Break),
    /// [`SESSION`]'s own session bearer on the hub, with the run lineage recorded: the
    /// control that the lineage alone leaves the repair as it was.
    OwnWithLineage,
}

/// The gateway's answer to one call under `bearer`, and the stored session's variables after it.
fn gateway_call_as(stored: &str, bearer: Bearer<'_>) -> Result<(Result<(), PolicyError>, Value)> {
    let hub = armed_hub(stored)?;
    let run = match bearer {
        Bearer::Run(lineage) => {
            let run = run_successor::seed(&hub)?;
            Some(lineage.apply(&hub, &run)?)
        }
        Bearer::OwnWithLineage => {
            run_successor::seed(&hub)?;
            None
        }
        Bearer::None | Bearer::Session(_) => None,
    };
    ensure!(
        variables(&hub)?[ACTIVATED] == Value::Null,
        "the stored session starts unactivated"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let answer = runtime.block_on(async {
        let mut extensions = Extensions::new();
        let routes = BTreeMap::from([(HOOKS_FAMILY.to_owned(), RouteBackend::Native)]);
        let policy =
            gateway(&routes, None, &mut extensions).context("the Native gateway answers")?;
        extensions.insert(hub.transcripts.clone());
        let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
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
                config,
                native_failures: Default::default(),
            },
            tools: NativeToolsSlot::default(),
            coordinator: Arc::new(SessionCoordinator::default()),
        };
        let _door = hook_extensions(inputs, &mut extensions).await;
        let mut ctx = CallContext::new(SESSION, Some(PROJECT.to_owned()));
        match (bearer, run) {
            (Bearer::Session(machine), _) => {
                ctx = ctx.with_authority(session_bearer(&hub, machine).await?);
            }
            (Bearer::OwnWithLineage, _) => {
                ctx = ctx.with_authority(session_bearer(&hub, HUB).await?);
            }
            (Bearer::Run(_), Some(run)) => {
                ctx = ctx.with_authority(verified(&hub, run_claims(&run)).await?);
            }
            (Bearer::None | Bearer::Run(_), _) => {}
        }
        let call = CanonicalCall {
            server: "fixture-server".to_owned(),
            tool: "fixture-tool".to_owned(),
            arguments: Map::new(),
        };
        tokio::time::timeout(WAIT, policy.before(&ctx, &call))
            .await
            .context("the gateway pass answers within its bound")
    })?;
    Ok((answer.map(drop), variables(&hub)?))
}

/// A gateway call under its own session's verified authority marks the stored session
/// activated and still answers.
#[test]
fn a_gateway_call_activates_its_stored_session() -> Result<()> {
    let activated = gateway_call(HUB, Some(HUB))?;
    ensure!(
        activated == Value::Bool(true),
        "the gateway's pass activated the stored session, got {activated}"
    );
    Ok(())
}

/// A bearer whose claims name a machine other than the stored row's scopes no repair: the
/// call still answers and the stored session stays unactivated.
#[test]
fn a_gateway_call_from_another_machine_leaves_the_session_unactivated() -> Result<()> {
    let activated = gateway_call(HUB, Some(OTHER_MACHINE))?;
    ensure!(
        activated == Value::Null,
        "a mismatched machine activated the stored session, got {activated}"
    );
    Ok(())
}

/// A call with no verified authority scopes no repair: the call still answers and the stored
/// session stays unactivated.
#[test]
fn a_gateway_call_without_an_authority_leaves_the_session_unactivated() -> Result<()> {
    let activated = gateway_call(HUB, None)?;
    ensure!(
        activated == Value::Null,
        "an unauthenticated call activated the stored session, got {activated}"
    );
    Ok(())
}

/// A node's stored session under that node's verified bearer is repaired in the node's scope:
/// the reconcile admits the row only under its own machine, so a hub-local scope would leave
/// it unactivated.
#[test]
fn a_gateway_call_activates_a_node_session_in_its_node_scope() -> Result<()> {
    let activated = gateway_call(NODE, Some(NODE))?;
    ensure!(
        activated == Value::Bool(true),
        "the node session was activated in its node's scope, got {activated}"
    );
    Ok(())
}

/// #27171 gate 1 (FAIL at RED for the live successor). A cleared pane's run token speaks for
/// its run's recorded successor, so the successor's stored row is repaired in its own scope.
/// Each broken lineage term (a foreign pair, the run on another machine, a finished run, a
/// run the row does not name back) scopes no repair, so the spawned session's block lists stay
/// unknown and the call is refused as unavailable. The control shows the recorded lineage
/// alone leaves the row's own bearer repairing it.
#[test]
fn a_run_successors_gateway_call_repairs_only_the_live_runs_recorded_successor() -> Result<()> {
    let activated = |(answer, variables): &(Result<(), PolicyError>, Value)| {
        answer.is_ok()
            && variables[ACTIVATED] == Value::Bool(true)
            && BLOCK_LISTS.iter().all(|list| variables[list].is_array())
    };
    let refused = |(answer, variables): &(Result<(), PolicyError>, Value)| {
        *answer == Err(PolicyError::Unavailable)
            && [ACTIVATED, REPAIR_BASELINE]
                .iter()
                .chain(&BLOCK_LISTS)
                .all(|key| variables.get(key).is_none())
    };
    let control = gateway_call_as(HUB, Bearer::OwnWithLineage)?;
    ensure!(
        activated(&control),
        "the row's own bearer still activates it with the lineage recorded, got {control:?}"
    );
    let mut wrong = Vec::new();
    for lineage in Break::ALL {
        let outcome = gateway_call_as(HUB, Bearer::Run(lineage))?;
        let expected = match lineage {
            Break::None => activated(&outcome),
            Break::ForeignPair | Break::OtherMachine | Break::NotLive | Break::OtherRunId => {
                refused(&outcome)
            }
        };
        if !expected {
            wrong.push(format!("{lineage:?}: {outcome:?}"));
        }
    }
    ensure!(
        wrong.is_empty(),
        "only the live run's recorded successor is answered and activated:\n{}",
        wrong.join("\n")
    );
    Ok(())
}
