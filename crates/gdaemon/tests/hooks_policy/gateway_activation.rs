//! RED 5279 (COORD condition 1): the gateway's rule pass runs the same session activation as
//! the hook door (result_handling.py:139-149). A gateway call for a stored session missing its
//! activation activates it through the activation production's `hook_extensions` composes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, Extensions, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::hook_runtime::gateway_slot::gateway;
use gobby_daemon::front_door::hook_runtime::hook_extensions::{
    HookExtensionInputs, hook_extensions,
};
use gobby_daemon::front_door::hook_runtime::observer_host::ObserverHost;
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall};
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_ingress::family::HOOKS_FAMILY;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use serde_json::{Map, Value};

use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const DEPLOYMENT: &str = "26898000-0000-4000-8000-0000000000f2";
/// The variable a completed activation sets (session_activation.py).
const ACTIVATED: &str = "_session_activation_completed";
/// The bound on one gateway pass.
const WAIT: Duration = Duration::from_secs(10);

/// A hub whose serve pool holds the write fence, as production's does, with a stored session
/// that was never activated.
fn armed_hub() -> Result<Hub> {
    let mut hub = Hub::new(Some(HUB))?;
    let pool = Pool::build(
        hub.database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-gateway-activation-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    hub.pool = Arc::new(pool.with_fence(WriteFence::new(DEPLOYMENT, 1)));
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('{DEPLOYMENT}', 1, 'synthetic')"
    ))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    Ok(hub)
}

fn variables(hub: &Hub) -> Result<Value> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let row = admin.query_opt(
        "SELECT variables FROM session_variables WHERE session_id::text = $1",
        &[&SESSION],
    )?;
    Ok(row.map_or(Value::Null, |row| row.get(0)))
}

/// A gateway call through serve's Native gateway, filled by production's `hook_extensions`,
/// marks the stored session activated and still answers.
#[test]
fn a_gateway_call_activates_its_stored_session() -> Result<()> {
    let hub = armed_hub()?;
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
        let ctx = CallContext::new(SESSION, Some(PROJECT.to_owned()));
        let call = CanonicalCall {
            server: "fixture-server".to_owned(),
            tool: "fixture-tool".to_owned(),
            arguments: Map::new(),
        };
        tokio::time::timeout(WAIT, policy.before(&ctx, &call))
            .await
            .context("the gateway pass answers within its bound")
    })?;
    ensure!(answer.is_ok(), "the gateway still answers, got {answer:?}");
    ensure!(
        variables(&hub)?[ACTIVATED] == Value::Bool(true),
        "the gateway's pass activated the stored session"
    );
    Ok(())
}
