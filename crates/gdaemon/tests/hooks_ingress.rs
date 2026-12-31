//! Hook ingress through the native front door.
//!
//! The expected values come from the recorded Python corpus in `tests/contracts/hooks`.
//! `execute_markers` rows are parity rows. `corrected_outcomes` rows carry the D18 native
//! refusal under `native`. Each row asserts its own status and body. The rows that resolve
//! before any adapter runs come first; the rows that reach the Claude or Codex adapter over
//! a run database follow (red 2b-door). Rows Python recorded over a synthetic adapter wait
//! for the scripted dispatch port (red 2b-seam).

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, Response, StatusCode};
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::hook_ledger::{ENVELOPE_PROCESSING_LEASE_TTL_SECONDS, Ledger};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::hook_runtime::hook_extensions::{
    HookDoor, HookExtensionInputs, hook_extensions_with_watchdog,
};
use gobby_daemon::front_door::hook_runtime::observer_host::ObserverHost;
use gobby_daemon::front_door::registry::selectable;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterExecutionPort, AdapterOutcome, AdmittedDelivery,
};
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_test_support::credentials::mint_session_token;
#[cfg(unix)]
use gobby_test_support::credentials::write_capability_signing_key;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::hook_execution::lane_handles;

#[path = "hooks_ingress/answer_hold.rs"]
mod answer_hold;
#[path = "hooks_ingress/answer_notice.rs"]
mod answer_notice;
#[path = "hooks_ingress/delivery_facts.rs"]
mod delivery_facts;
#[path = "hooks_ingress/door_composition.rs"]
mod door_composition;
#[path = "hooks_ingress/fail_safe_door.rs"]
mod fail_safe_door;
#[path = "hooks_ingress/fence_carry.rs"]
mod fence_carry;
#[path = "hooks_ingress/replay.rs"]
mod replay;
#[path = "hooks_ingress/run_command.rs"]
mod run_command;
#[path = "hooks_ingress/session_admission.rs"]
mod session_admission;
#[path = "hooks_ingress/session_credential.rs"]
mod session_credential;

#[cfg(windows)]
#[tokio::test]
async fn windows_unix_only_hook_effects_refuse_before_mutation() -> anyhow::Result<()> {
    use crate::node_support::fake_hub::FakeHub;
    use gobby_daemon::{
        front_door::{hook_runtime::path_host::HubPathFacts, relay::HubRelay},
        nodes::{
            agents::{NodeAgents, launch::LaunchContext, sandbox::runtime::SrtInstallation},
            hooks::{drain::drain_once, ledger::Ledger},
        },
        state::NodeServices,
    };

    let hub = FakeHub::start().await?;
    let home = tempfile::tempdir()?;
    let node = NodeServices {
        bootstrap_path: home.path().join("bootstrap.yaml"),
        relay: HubRelay::new(&hub.origin, None)?,
        serves_attachments: false,
        serves_chat_history: false,
        hook_ledger: Ledger::new(home.path().join("hooks/inbox")),
        agents: Arc::new(NodeAgents::open(home.path())?),
        launch: Arc::new(LaunchContext {
            installation: SrtInstallation {
                root: Default::default(),
                node: Default::default(),
                runner: Default::default(),
            },
            front_door_url: hub.origin.clone(),
            home: home.path().to_path_buf(),
            path_env: String::new(),
            ambient: Default::default(),
            cache_env: Default::default(),
            daemon_port: 0,
            websocket_port: 0,
            platform: "windows".to_owned(),
        }),
    };
    let ledger = &node.hook_ledger;
    std::fs::create_dir_all(&ledger.inbox)?;
    let pending = ledger.inbox.join("pending.json");
    let bytes = b"preserve the pending hook bytes";
    std::fs::write(&pending, bytes)?;
    let before = std::fs::read_dir(&ledger.inbox)?.count();

    let error = drain_once(&node, ledger)
        .await
        .expect_err("Windows must refuse the POSIX spool drain");
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind),
        Some(std::io::ErrorKind::Unsupported)
    );
    assert_eq!(std::fs::read(pending)?, bytes);
    assert_eq!(std::fs::read_dir(&ledger.inbox)?.count(), before);
    assert!(!ledger.inbox.join(".drain.lock").exists());
    assert!(!ledger.inbox.join(".drain-claims").exists());
    assert!(hub.requests().is_empty());
    assert!(HubPathFacts::from_process().is_none());
    hub.shutdown().await;
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn unsupported_file_effects_preserve_unowned_paths() -> anyhow::Result<()> {
    use gobby_agents::effects::{
        LocalRemovalSurface, LocalRemoveOutcome, LocalWorkspaceRemove, MachineEffects,
        WorkspaceMode,
    };
    use gobby_daemon::{
        agent_effects::AgentEffects, checkout_cargo_link::link_checkout_cargo_target,
    };

    let temp = tempfile::tempdir()?;
    let home = temp.path().canonicalize()?;
    let worktree = home.join("worktrees/project/recovery");
    let clone = home.join("clones/project/ordinary");
    let source = home.join("source");
    let git_info = source.join(".git/info");
    let checkout_git_info = worktree.join(".git/info");
    std::fs::create_dir_all(&checkout_git_info)?;
    std::fs::create_dir_all(&git_info)?;
    std::fs::create_dir_all(&clone)?;
    let generated = worktree.join("Cargo.toml");
    let cloned_file = clone.join("preserve.txt");
    let exclude = git_info.join("exclude");
    let checkout_exclude = checkout_git_info.join("exclude");
    let receipt_root = home.join("cargo-cache");
    let worktree_lock = home.join("worktrees/project/.recovery.removal.lock");
    let clone_lock = home.join("clones/project/.ordinary.removal.lock");
    std::fs::write(&generated, b"[workspace]\n")?;
    std::fs::write(&cloned_file, b"preserve the clone\n")?;
    std::fs::write(&exclude, b"# existing exclusion\n")?;
    std::fs::write(&checkout_exclude, b"# existing checkout exclusion\n")?;

    // This pool is constructed but never opened by the refused operation.
    let pool = run_pool("postgresql://127.0.0.1:9/unused");
    let effects = AgentEffects::new(home, None, pool);
    let project_id = Uuid::parse_str(PROJECT_ID)?;
    for (path, branch, mode, surface) in [
        (
            &worktree,
            Some("recovery"),
            WorkspaceMode::Worktree,
            LocalRemovalSurface::Recovery,
        ),
        (
            &worktree,
            Some("recovery"),
            WorkspaceMode::Worktree,
            LocalRemovalSurface::Http,
        ),
        (&clone, None, WorkspaceMode::Clone, LocalRemovalSurface::Mcp),
    ] {
        let outcome = effects
            .local_workspace_remove(LocalWorkspaceRemove {
                project_id,
                mode,
                path: path.clone(),
                branch_name: branch.map(str::to_owned),
                source_root: source.clone(),
                base_branch: None,
                force: false,
                force_delete_branch: false,
                merged_into: None,
                surface,
                leaving_session: None,
                #[cfg(unix)]
                admission: None,
            })
            .await;
        assert!(
            matches!(
                &outcome,
                LocalRemoveOutcome::Refused { error_code: Some(code), .. } if code == "unsupported_platform"
            ),
            "{mode:?} via {surface:?}: {outcome:?}"
        );
    }
    assert!(!worktree_lock.exists());
    assert!(!clone_lock.exists());
    assert_eq!(std::fs::read(cloned_file)?, b"preserve the clone\n");
    assert!(!link_checkout_cargo_target(
        &receipt_root,
        &worktree,
        PROJECT_ID
    ));
    assert!(!receipt_root.exists());
    assert!(!worktree.join("target").exists());
    assert_eq!(std::fs::read(generated)?, b"[workspace]\n");
    assert_eq!(std::fs::read(exclude)?, b"# existing exclusion\n");
    assert_eq!(
        std::fs::read(checkout_exclude)?,
        b"# existing checkout exclusion\n"
    );
    Ok(())
}

const HOOK_PATH: &str = "/api/hooks/execute";
const ENVELOPE_HEADER: &str = "x-gobby-envelope-id";
pub(crate) const PEER: &str = "127.0.0.1:4100";
const BREAK_GLASS_HEADER: &str = "x-gobby-break-glass";
/// The break-glass credential every test home holds, generated once per test process.
/// Python recorded the rows with every request authenticated as break-glass and no identity
/// (`tests/servers/conftest.py` `authenticate_test_server`), so an unkeyed post presents it.
static BREAK_GLASS: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
/// The capability signing key every test home holds, generated once per test process. A post
/// that names its session presents that session's own token signed with it, as ghook presents
/// the credential Python's `issue_session_api_token` minted: a session selector beside
/// break-glass is refused 403 `session_requires_bound_credential`, in Python as here.
pub(crate) static SIGNING_KEY: LazyLock<[u8; 32]> = LazyLock::new(|| {
    let mut key = [0; 32];
    key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key
});
const PROJECT_HEADER: &str = "x-gobby-project-id";
const HOST: &str = "127.0.0.1:60887";
/// The backend the proxy would reach; nothing listens there.
const BACKEND: &str = "127.0.0.1:9";
pub(crate) const HUB_MACHINE_ID: &str = "7a1e2b3c-4d5e-4f60-8172-839405162738";
const REMOTE_MACHINE_ID: &str = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1b";
const NON_UUID_MACHINE_ID: &str = "synthetic-remote-machine";

fn corpus_rows(kind: &str) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/hooks");
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(root.join("manifest.json")).expect("the hook ingress manifest"),
    )
    .expect("manifest JSON");
    for name in manifest["cases"].as_array().expect("manifest cases") {
        let path = root.join(name.as_str().expect("a case path"));
        let case: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("a case file")).expect("case JSON");
        if case["kind"] == kind {
            return case["rows"].clone();
        }
    }
    panic!("the manifest lists no {kind} case");
}

/// Resolves one synthetic key to one remote machine and counts every lookup.
pub(crate) struct RemoteKey {
    pub(crate) known_hash: String,
    pub(crate) machine_id: String,
    pub(crate) calls: AtomicUsize,
}

impl KeyResolver for RemoteKey {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let identity = (key_hash == self.known_hash).then(|| KeyIdentity {
            user_id: "synthetic-user".into(),
            machine_id: self.machine_id.clone(),
            key_id: "synthetic-key".into(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

pub(crate) fn known_key() -> String {
    api_key_format::encode(&[7; 32])
}

/// What a test door's context carries beyond the defaults.
#[derive(Default)]
pub(crate) struct DoorParts {
    pub(crate) serve_pool: Option<Arc<Pool>>,
    pub(crate) extensions: ContextExtensions,
    pub(crate) config: Option<ConfigEpoch>,
}

pub(crate) fn context(home: &Path, parts: DoorParts) -> FamilyContext {
    let epoch = parts.config.unwrap_or_else(ConfigEpoch::unpublished);
    let (config_publisher, config) = config_channel(epoch);
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: parts.serve_pool,
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: parts.extensions,
    })
}

/// The front door with the hooks family routed Native over `home`.
fn door(home: &Path, resolver: Arc<RemoteKey>) -> FrontDoor {
    door_with(home, resolver, DoorParts::default())
}

/// The hooks-Native door whose context carries `parts`.
pub(crate) fn door_with(home: &Path, resolver: Arc<RemoteKey>, parts: DoorParts) -> FrontDoor {
    door_over(home, resolver, Arc::new(context(home, parts)))
}

/// The hooks-Native door composed through production's `hook_extensions` over the hub at
/// `pool`, its adapter port bound from the final context as serve binds it. The returned
/// `HookDoor` owns the binding; dropping it unbinds the port.
pub(crate) async fn composed_door(
    home: &Path,
    resolver: Arc<RemoteKey>,
    pool: Arc<Pool>,
) -> (FrontDoor, HookDoor, Arc<FamilyContext>) {
    let (hook_door, context) = compose(home, pool).await;
    hook_door.bind(&context);
    let door = door_over(home, resolver, Arc::clone(&context));
    (door, hook_door, context)
}

/// The final context `hook_extensions` composes over `pool`, with its adapter port not yet
/// bound.
async fn compose(home: &Path, pool: Arc<Pool>) -> (HookDoor, Arc<FamilyContext>) {
    compose_seeded(home, pool, ContextExtensions::default()).await
}

/// [`compose`] over `extensions` that serve inserted before the door, as its gateway call does.
async fn compose_seeded(
    home: &Path,
    pool: Arc<Pool>,
    extensions: ContextExtensions,
) -> (HookDoor, Arc<FamilyContext>) {
    compose_with_inputs(home, pool, extensions, Vec::new()).await
}

async fn compose_with_environment(
    home: &Path,
    pool: Arc<Pool>,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
) -> (HookDoor, Arc<FamilyContext>) {
    compose_with_inputs(home, pool, ContextExtensions::default(), environment).await
}

async fn compose_with_inputs(
    home: &Path,
    pool: Arc<Pool>,
    mut extensions: ContextExtensions,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
) -> (HookDoor, Arc<FamilyContext>) {
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let user_home = home.join("user-home");
    // Serve inserts the transcript host beside the door, and the door reads its permits and
    // unconfigured archive from it (serve.rs, serve/hook_door.rs).
    let transcripts = TranscriptHost::new(Arc::clone(&pool), home.to_path_buf());
    let archive_dir = transcripts.archive_root(None);
    let transcript_permits = Arc::clone(transcripts.permits());
    let hub: Uuid = HUB_MACHINE_ID.parse().expect("the hub machine id");
    let lanes = lane_handles(&pool, &transcripts, home, hub);
    extensions.insert(transcripts);
    let hook_door = hook_extensions_with_watchdog(
        HookExtensionInputs {
            pool: Arc::clone(&pool),
            hub,
            home: home.to_path_buf(),
            user_home: Some(user_home.clone()),
            environment,
            observer: ObserverHost {
                user_home,
                archive_dir,
                transcript_permits,
                config,
                native_failures: Default::default(),
            },
            tools: NativeToolsSlot::default(),
            coordinator: Arc::new(
                gobby_ingress::sessions::coordinator::SessionCoordinator::default(),
            ),
        },
        &mut extensions,
        Some(PathBuf::from(env!("CARGO_BIN_EXE_gdaemon"))),
    )
    .await;
    extensions.insert(lanes);
    let context = Arc::new(context(
        home,
        DoorParts {
            serve_pool: Some(pool),
            extensions,
            config: None,
        },
    ));
    (hook_door, context)
}

/// The hooks-Native door over `context`.
pub(crate) fn door_over(
    home: &Path,
    resolver: Arc<RemoteKey>,
    context: Arc<FamilyContext>,
) -> FrontDoor {
    door_over_form(
        home,
        resolver,
        context,
        gobby_core::family::StartForm::Worker,
    )
}

pub(crate) fn door_over_form(
    home: &Path,
    resolver: Arc<RemoteKey>,
    context: Arc<FamilyContext>,
    form: gobby_core::family::StartForm,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new(
            "synthetic-secret".into(),
            Some(resolver as Arc<dyn KeyResolver>),
            home.join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    let backend: SocketAddr = BACKEND.parse().expect("the backend address");
    let mut state = FrontDoorState::new(backend, BackendState::Down, auth)
        .with_credential_home(home.to_path_buf())
        .with_agent_authority(Arc::new(LiveSessions));
    state.client = gobby_daemon::front_door::proxy::client_for(form);
    state.context = context;
    let families = selectable(None, home);
    let routes = BTreeMap::from([("hooks".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

/// Hub state under which every session a test token names is live. Production reads the
/// session row (`HubAgentAuthority`); these homes carry no hub.
struct LiveSessions;

impl AgentAuthority for LiveSessions {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(claims.kind == "session") })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

pub(crate) struct Home {
    _dir: tempfile::TempDir,
    pub(crate) path: PathBuf,
}

impl Home {
    pub(crate) fn new(hub_machine: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("a temporary home");
        let path = dir.path().to_path_buf();
        std::fs::create_dir_all(path.join("hooks/inbox/processed")).expect("the inbox");
        if let Some(machine) = hub_machine {
            std::fs::write(path.join("machine_id"), machine).expect("the hub machine id");
        }
        let break_glass = path.join("break_glass");
        std::fs::write(&break_glass, BREAK_GLASS.as_str()).expect("the break-glass credential");
        #[cfg(unix)]
        std::fs::set_permissions(&break_glass, std::fs::Permissions::from_mode(0o600))
            .expect("an owner-only break-glass file");
        #[cfg(unix)]
        write_capability_signing_key(&path, &SIGNING_KEY).expect("the capability signing key");
        Self { _dir: dir, path }
    }

    fn ledger(&self) -> Ledger {
        Ledger::new(self.path.join("hooks/inbox"))
    }

    fn marker_path(&self, envelope_id: &str) -> PathBuf {
        let digest = Sha256::digest(envelope_id.as_bytes());
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        self.path.join(format!("hooks/inbox/processed/{name}.json"))
    }
}

fn envelope(machine_id: &str, hook_type: Value) -> Value {
    json!({
        "schema_version": 1,
        "enqueued_at": "2026-01-01T00:00:00Z",
        "critical": false,
        "response_capability": "hook-response.v1",
        "hook_type": hook_type,
        "source": "claude",
        "input_data": {"machine_id": machine_id, "message": "synthetic ingress fixture"},
    })
}

pub(crate) fn hook_post(envelope_id: &str, body: &Value, bearer: Option<&str>) -> Request<Body> {
    let mut request = Request::post(HOOK_PATH)
        .body(Body::from(
            serde_json::to_vec(body).expect("envelope bytes"),
        ))
        .expect("a hook request");
    let headers = request.headers_mut();
    headers.insert("host", HeaderValue::from_static(HOST));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert(
        ENVELOPE_HEADER,
        HeaderValue::from_str(envelope_id).expect("an envelope header"),
    );
    match bearer {
        Some(key) => {
            headers.insert(
                "authorization",
                HeaderValue::from_str(&format!("Bearer {key}")).expect("a bearer header"),
            );
        }
        None => {
            headers.insert(
                BREAK_GLASS_HEADER,
                HeaderValue::from_str(&BREAK_GLASS).expect("a break-glass header"),
            );
        }
    }
    request
}

pub(crate) async fn observe(response: Response<Body>) -> Value {
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("the response body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    json!({"status": status, "body": body})
}

fn expected(row: &Value) -> Value {
    json!({"status": row["status"], "body": row["body"]})
}

/// Collects every row's outcome so one run reports each mismatch against its own row.
#[derive(Default)]
struct Rows {
    mismatches: Vec<String>,
}

impl Rows {
    fn check(&mut self, name: &str, want: Value, got: Value) {
        if want != got {
            self.mismatches
                .push(format!("{name}: expected {want} observed {got}"));
        }
    }

    /// Empty when every row matched; otherwise each mismatch, for the test's own assertion.
    fn report(self) -> String {
        if self.mismatches.is_empty() {
            return String::new();
        }
        format!("hook ingress rows differ:\n{}", self.mismatches.join("\n"))
    }
}

pub(crate) fn unkeyed_resolver() -> Arc<RemoteKey> {
    Arc::new(RemoteKey {
        known_hash: api_key_format::hash(&known_key()),
        machine_id: REMOTE_MACHINE_ID.into(),
        calls: AtomicUsize::new(0),
    })
}

#[tokio::test]
async fn ingress_sequences_replay() {
    let markers = corpus_rows("execute_markers");
    let corrected = corpus_rows("corrected_outcomes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let ledger = home.ledger();
    let processing = "n-1767225600000-fixture-processing";
    let malformed = "n-1767225600000-fixture-malformed";
    let response_less = "n-1767225600000-fixture-response-less";
    let terminal = "n-1767225600000-fixture-terminal";
    let stop = "n-1767225600000-fixture-stop-fresh";
    ledger
        .claim(processing)
        .await
        .expect("the processing claim")
        .expect("a fresh claim");
    std::fs::write(home.marker_path(malformed), "{}").expect("the malformed marker");
    ledger
        .mark_processed(response_less, None, Some("Notification"))
        .await
        .expect("the response-less marker");
    ledger
        .mark_processed(
            terminal,
            Some(json!({"continue": true})),
            Some("Notification"),
        )
        .await
        .expect("the terminal marker");
    ledger
        .mark_processed(
            stop,
            Some(json!({"decision": "block", "reason": "synthetic stop hold"})),
            Some("Stop"),
        )
        .await
        .expect("the fresh STOP marker");

    let door = door(&home.path, unkeyed_resolver());
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut rows = Rows::default();
    for (name, envelope_id, machine, hook_type) in [
        (
            "machine_mismatch",
            "n-1767225600000-fixture-machine",
            "fixture-foreign-machine",
            "Notification",
        ),
        ("processing", processing, HUB_MACHINE_ID, "Notification"),
        (
            "malformed_marker",
            malformed,
            HUB_MACHINE_ID,
            "Notification",
        ),
        (
            "processed_without_response",
            response_less,
            HUB_MACHINE_ID,
            "Notification",
        ),
        (
            "duplicate_terminal_response",
            terminal,
            HUB_MACHINE_ID,
            "Notification",
        ),
        ("stop_fresh", stop, HUB_MACHINE_ID, "Stop"),
    ] {
        let body = envelope(machine, json!(hook_type));
        let response = door
            .handle(hook_post(envelope_id, &body, None), peer, false)
            .await;
        rows.check(name, expected(&markers[name]), observe(response).await);
    }
    let body = envelope(HUB_MACHINE_ID, json!(5));
    let response = door
        .handle(
            hook_post("n-1767225600000-fixture-hook-type", &body, None),
            peer,
            false,
        )
        .await;
    rows.check(
        "non_string_hook_type",
        expected(&corrected["non_string_hook_type"]["native"]),
        observe(response).await,
    );
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

#[tokio::test]
async fn saved_hook_replies_only_strip_agy_continuations() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let ledger = home.ledger();
    let door = door(&home.path, unkeyed_resolver());
    let peer = PEER.parse().expect("the peer address");
    let reason = json!({"decision": "continue", "reason": "synthetic stop"});
    let post = json!({"terminationBehavior": "force_continue", "injectSteps": [
        {"ephemeralMessage": "synthetic denial"},
    ]});
    let refusal = json!({"decision": "deny", "reason": "synthetic tool refusal"});
    for (name, source, kind, original, expected, with_receipt) in [
        ("agy-stop", "agy", "Stop", reason.clone(), json!({}), true),
        (
            "agy-post",
            "agy",
            "PostInvocation",
            post.clone(),
            json!({"injectSteps": post["injectSteps"]}),
            true,
        ),
        (
            "agy-post-without-receipt",
            "agy",
            "PostInvocation",
            post.clone(),
            json!({"injectSteps": post["injectSteps"]}),
            false,
        ),
        (
            "claude-stop",
            "claude",
            "Stop",
            reason.clone(),
            reason,
            true,
        ),
        (
            "agy-tool",
            "agy",
            "PreToolUse",
            refusal.clone(),
            refusal,
            true,
        ),
    ] {
        let id = format!("n-1767225600000-fixture-{name}");
        let mut original = original;
        let mut expected = expected;
        if with_receipt {
            // The door in this test has no receipt store. It can only return the saved field.
            let receipt = json!({
                "receipt_id": "ec684b63-171e-4966-98f4-de5bb2084dbf",
                "original_envelope_id": id,
                "delivery_generation": 1,
            });
            original["_gobby_delivery_receipt"] = receipt.clone();
            expected["_gobby_delivery_receipt"] = receipt;
        }
        ledger
            .mark_processed(&id, Some(original.clone()), Some(kind))
            .await
            .expect("the terminal marker");
        let mut body = envelope(HUB_MACHINE_ID, json!(kind));
        body["source"] = json!(source);
        let response = door.handle(hook_post(&id, &body, None), peer, false).await;
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("saved reply bytes");
        if expected == original {
            assert_eq!(bytes.as_ref(), expected.to_string().as_bytes(), "{name}");
        } else {
            let reply: Value = serde_json::from_slice(&bytes).expect("filtered saved reply");
            assert_eq!(reply, expected, "{name}");
        }
        assert_eq!(
            ledger
                .terminal_response(&id, None)
                .await
                .expect("read the terminal marker"),
            Some(original),
            "{name} keeps its original saved reply"
        );
    }
}

#[tokio::test]
async fn an_in_flight_agy_duplicate_never_forces_a_second_continuation() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let gate = Gate::new(false);
    let mut resolution = continue_answer();
    resolution.response =
        Map::from_iter([("terminationBehavior".to_owned(), json!("force_continue"))]);
    let adapter = ScriptedAdapter::new([Step::GatedOutcome(Arc::clone(&gate), resolution)]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer = PEER.parse().expect("the peer address");
    let id = "n-1767225600000-fixture-agy-in-flight";
    let mut body = envelope(HUB_MACHINE_ID, json!("PostInvocation"));
    body["source"] = json!("agy");
    let first = door.handle(hook_post(id, &body, None), peer, false);
    let concurrent = async {
        gate.wait_started().await;
        let response = door.handle(hook_post(id, &body, None), peer, false).await;
        gate.open();
        response
    };
    let (first, concurrent) = tokio::join!(first, concurrent);
    assert_eq!(concurrent.status(), StatusCode::CONFLICT);
    assert!(observe(concurrent).await["body"]["terminationBehavior"].is_null());
    assert_eq!(
        observe(first).await["body"]["terminationBehavior"],
        "force_continue"
    );
    let replay = door.handle(hook_post(id, &body, None), peer, false).await;
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(observe(replay).await["body"], json!({}));
    assert_eq!(adapter.calls(), 1);
}

#[tokio::test]
async fn delivery_origin_and_unavailable_checkout() {
    let corrected = corpus_rows("corrected_outcomes");
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut rows = Rows::default();
    for (name, hub_machine, remote) in [
        ("hub_machine_missing", None, REMOTE_MACHINE_ID),
        (
            "remote_machine_not_uuid",
            Some(HUB_MACHINE_ID),
            NON_UUID_MACHINE_ID,
        ),
    ] {
        let home = Home::new(hub_machine);
        let resolver = Arc::new(RemoteKey {
            known_hash: api_key_format::hash(&known_key()),
            machine_id: remote.into(),
            calls: AtomicUsize::new(0),
        });
        let door = door(&home.path, Arc::clone(&resolver));
        let body = envelope(remote, json!("Notification"));
        let envelope_id = format!("n-1767225600000-fixture-{name}");
        let response = door
            .handle(
                hook_post(&envelope_id, &body, Some(&known_key())),
                peer,
                false,
            )
            .await;
        rows.check(
            name,
            expected(&corrected[name]["native"]),
            observe(response).await,
        );
        assert!(
            resolver.calls.load(Ordering::SeqCst) >= 1,
            "{name}: the front door resolved the key"
        );
    }
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

/// Harness control: the hook POST passes front-door authentication with and without a key.
#[tokio::test]
async fn hook_posts_pass_front_door_authentication() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let resolver = unkeyed_resolver();
    let door = door(&home.path, Arc::clone(&resolver));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    for (envelope_id, bearer) in [
        ("n-1767225600000-fixture-control-local", None),
        ("n-1767225600000-fixture-control-keyed", Some(known_key())),
    ] {
        let body = envelope(HUB_MACHINE_ID, json!("Notification"));
        let response = door
            .handle(
                hook_post(envelope_id, &body, bearer.as_deref()),
                peer,
                false,
            )
            .await;
        let status = response.status().as_u16();
        assert!(
            status != 401 && status != 404,
            "{envelope_id}: the front door refused the hook POST with {status}"
        );
    }
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1, "one keyed lookup");
}

// Red 2b-door: rows that reach the adapter, observed black-box through the door with hooks
// Native. Python recorded them over a real hook manager, the Claude or Codex adapter and a
// cloned hub database (`tests/contracts/test_hook_ingress_sequences.py`). The Droid, Grok, AGY
// and Git parts of the five-CLI decisions wait for their adapters (docs/port/plan-drift.md).

pub(crate) const PROJECT_ID: &str = "5d0c0e4e-1f2a-4b3c-8d4e-5f6a7b8c9d0e";
const PROJECT_NAME: &str = "synthetic-app";
const USER_ID: &str = "8b1e2b3c-4d5e-4f60-8172-839405162738";
const SESSION_ID: &str = "3f2b1c0d-9e8f-4a7b-8c6d-5e4f3a2b1c0d";
const CODEX_SESSION_ID: &str = "019a8c2e-4b5d-7e6f-8a9b-0c1d2e3f4a5b";

/// The recorder's denial rule: a Bash `rm -rf` before a tool runs.
fn denial_rule() -> Value {
    json!({
        "event": "before_tool",
        "effects": [{
            "type": "block",
            "tools": ["Bash"],
            "command_pattern": "\\brm\\s+-rf\\b",
            "reason": "Recursive removal is not allowed here.",
        }],
    })
}

/// The recorder's context rule, injected on a prompt.
fn context_rule() -> Value {
    json!({
        "event": "before_agent",
        "effects": [{"type": "inject_context", "template": "synthetic ingress context"}],
    })
}

/// Seeds the recorder's user, hub machine and the two synthetic rules.
fn seed_rule_hub(url: &str) {
    let mut client = connect_readwrite_without_grant(url).expect("connect the run database");
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1::text::uuid, 'corpus@example.invalid', 'synthetic-corpus', 'unused')",
            &[&USER_ID],
        )
        .expect("insert the user");
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
            &[&HUB_MACHINE_ID, &USER_ID],
        )
        .expect("insert the hub machine");
    for (name, body) in [
        ("synthetic-ingress-deny-recursive-remove", denial_rule()),
        ("synthetic-ingress-prompt-context", context_rule()),
    ] {
        client
            .execute(
                "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags) \
                 VALUES (gen_random_uuid(), $1, 10, $2::text::jsonb, true, '[\"default\"]'::jsonb)",
                &[&name, &body.to_string()],
            )
            .expect("insert a synthetic rule");
    }
}

fn run_pool(url: &str) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-hooks-ingress-test".into(),
                acquire_timeout: std::time::Duration::from_secs(5),
            },
        )
        .expect("a run database pool"),
    )
}

/// A checkout carrying the synthetic project's marker file, as the recorder builds it.
fn checkout() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("a temporary checkout");
    let root = dir
        .path()
        .canonicalize()
        .expect("the canonical checkout")
        .join("app");
    std::fs::create_dir_all(root.join(".gobby")).expect("the project directory");
    std::fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT_ID, "name": PROJECT_NAME}).to_string(),
    )
    .expect("the project marker");
    let root = root.to_str().expect("a UTF-8 checkout path").to_owned();
    (dir, root)
}

fn claude_payload(project: &str, event: &str, fields: Value) -> Value {
    let mut payload = json!({
        "hook_event_name": event,
        "session_id": SESSION_ID,
        "transcript_path": format!("{project}/.provider/{SESSION_ID}.jsonl"),
        "cwd": project,
        "machine_id": HUB_MACHINE_ID,
        "permission_mode": "default",
    });
    merge(&mut payload, fields);
    payload
}

fn codex_payload(project: &str, event: &str, fields: Value) -> Value {
    let mut payload = json!({
        "hook_event_name": event,
        "session_id": CODEX_SESSION_ID,
        "turn_id": "turn-1",
        "transcript_path": format!("{project}/.provider/rollout-{CODEX_SESSION_ID}.jsonl"),
        "cwd": project,
        "model": "gpt-5-codex",
        "machine_id": HUB_MACHINE_ID,
    });
    merge(&mut payload, fields);
    payload
}

fn merge(payload: &mut Value, fields: Value) {
    let Value::Object(fields) = fields else {
        panic!("payload fields must be an object");
    };
    payload
        .as_object_mut()
        .expect("a payload object")
        .extend(fields);
}

pub(crate) fn delivery(source: &str, hook_type: &str, input_data: Value) -> Value {
    json!({
        "schema_version": 1,
        "enqueued_at": "2026-01-01T00:00:00Z",
        "critical": false,
        "response_capability": "hook-response.v1",
        "hook_type": hook_type,
        "source": source,
        "input_data": input_data,
    })
}

pub(crate) async fn run_block_and_replay(url: &str) {
    let seed_url = url.to_owned();
    tokio::task::spawn_blocking(move || seed_rule_hub(&seed_url))
        .await
        .expect("seed the ingress rules");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let (_checkout, project) = checkout();
    let (door, _hook_door, _context) =
        composed_door(&home.path, unkeyed_resolver(), run_pool(url)).await;
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let start = delivery(
        "claude",
        "session-start",
        claude_payload(&project, "SessionStart", json!({"source": "startup"})),
    );
    let start = door
        .handle(
            hook_post("n-1767225600000-fixture-stats-start", &start, None),
            peer,
            false,
        )
        .await;
    let start = observe(start).await;
    assert_eq!(start["status"], 200, "fixture session start: {start}");

    let body = delivery(
        "claude",
        "pre-tool-use",
        claude_payload(
            &project,
            "PreToolUse",
            json!({
                "tool_name": "Bash",
                "tool_input": {"command": "rm -rf build"},
                "tool_use_id": "toolu_fixture_stats_denial",
            }),
        ),
    );
    let envelope_id = "n-1767225600000-fixture-stats-denial";
    let blocked = door
        .handle(hook_post(envelope_id, &body, None), peer, false)
        .await;
    let blocked = observe(blocked).await;
    let denial = expected(&corpus_rows("rule_outcomes")["denial"]);
    assert_eq!(blocked["status"], denial["status"]);
    assert_eq!(
        blocked["body"]["hookSpecificOutput"],
        denial["body"]["hookSpecificOutput"]
    );
    let replay = door
        .handle(hook_post(envelope_id, &body, None), peer, false)
        .await;
    assert_eq!(replay.status().as_u16(), 200);
}

/// The platform session id is minted per run; the recorder scrubs it to `<session>`.
fn scrub_session(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(scrub_session_text(&text)),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, scrub_session(item)))
                .collect(),
        ),
        other => other,
    }
}

fn scrub_session_text(text: &str) -> String {
    const MARK: &str = "Gobby Session ID: ";
    let Some(start) = text.find(MARK) else {
        return text.to_owned();
    };
    let after = &text[start + MARK.len()..];
    let Some(open) = after.find(" (") else {
        return text.to_owned();
    };
    let id_start = start + MARK.len() + open + 2;
    let id_end = id_start + 36;
    if text.get(id_end..id_end + 1) != Some(")") {
        return text.to_owned();
    }
    format!("{}<session>{}", &text[..id_start], &text[id_end..])
}

/// The rule pass renders one synthetic denial for each CLI whose adapter has landed: the
/// Claude row `denial` and the Codex row `codex_denial`, each after its CLI's SessionStart.
/// Hub-backed: without DATABASE_URL naming the isolated test hub it fails.
#[test]
fn five_cli_decisions_and_git_exit_codes() {
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    seed_rule_hub(run.url());
    let rules = corpus_rows("rule_outcomes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let (_checkout, project) = checkout();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let (door, _hook_door, _context) =
            composed_door(&home.path, unkeyed_resolver(), run_pool(run.url())).await;
        let peer: SocketAddr = PEER.parse().expect("the peer address");
        let mut rows = Rows::default();
        let deliver = async |envelope_id: &str, body: Value| {
            let response = door
                .handle(hook_post(envelope_id, &body, None), peer, false)
                .await;
            let mut observed = observe(response).await;
            observed["body"] = scrub_session(observed["body"].take());
            observed
        };
        let claude_start = deliver(
            "n-1767225600000-fixture-session-start",
            delivery(
                "claude",
                "session-start",
                claude_payload(&project, "SessionStart", json!({"source": "startup"})),
            ),
        )
        .await;
        rows.check(
            "claude_session_start_status",
            json!(200),
            claude_start["status"].clone(),
        );
        // The recorder's prompt delivery precedes the denial; its context row is held.
        deliver(
            "n-1767225600000-fixture-rule-context",
            delivery(
                "claude",
                "user-prompt-submit",
                claude_payload(
                    &project,
                    "UserPromptSubmit",
                    json!({"prompt": "Summarise the open tasks in this project."}),
                ),
            ),
        )
        .await;
        let denial = deliver(
            "n-1767225600000-fixture-rule-denial",
            delivery(
                "claude",
                "pre-tool-use",
                claude_payload(
                    &project,
                    "PreToolUse",
                    json!({
                        "tool_name": "Bash",
                        "tool_input": {"command": "rm -rf build"},
                        "tool_use_id": "toolu_ingress_denial",
                    }),
                ),
            ),
        )
        .await;
        rows.check("denial", expected(&rules["denial"]), denial);
        let codex_start = deliver(
            "n-1767225600000-fixture-codex-session-start",
            delivery(
                "codex",
                "SessionStart",
                codex_payload(&project, "SessionStart", json!({"source": "startup"})),
            ),
        )
        .await;
        rows.check(
            "codex_session_start_status",
            json!(200),
            codex_start["status"].clone(),
        );
        let codex_denial = deliver(
            "n-1767225600000-fixture-rule-codex-denial",
            delivery(
                "codex",
                "PreToolUse",
                codex_payload(
                    &project,
                    "PreToolUse",
                    json!({
                        "tool_name": "Bash",
                        "tool_input": {"command": "rm -rf build"},
                        "tool_use_id": "call_ingress_denial",
                    }),
                ),
            ),
        )
        .await;
        rows.check(
            "codex_denial",
            expected(&rules["codex_denial"]),
            codex_denial,
        );
        let report = rows.report();
        assert!(report.is_empty(), "{report}");
    });
}

/// With no serve pool the hook manager has nothing to run on, and the door answers as
/// Python's route does without a manager: 503 `HookManager not initialized`.
#[tokio::test]
async fn absent_manager_answers_retry_unavailable() {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let door = door(&home.path, unkeyed_resolver());
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let response = door
        .handle(
            hook_post("n-1767225600000-fixture-manager-unavailable", &body, None),
            peer,
            false,
        )
        .await;
    let mut rows = Rows::default();
    rows.check(
        "manager_unavailable",
        expected(&retry["manager_unavailable"]),
        observe(response).await,
    );
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

/// The Notification envelope with `levels` nested JSON containers in all: the envelope
/// object, its `input_data` object, and a chain of arrays under `input_data.nested`.
fn nested_envelope(levels: usize) -> Value {
    let mut chain = json!([]);
    for _ in 3..levels {
        chain = Value::Array(vec![chain]);
    }
    let mut body = envelope(HUB_MACHINE_ID, json!("Notification"));
    body["input_data"]["nested"] = chain;
    body
}

/// serde_json parses 127 nested containers and refuses the 128th
/// (`serde_json::de::Deserializer::remaining_depth`). The door answers a body past that bound
/// as it answers any body that is not a JSON object: 400 `JSON object required`, before the
/// envelope is claimed. The same envelope one level shallower parses and reaches the
/// absent hook manager.
#[tokio::test]
async fn a_body_nested_past_the_parse_bound_is_refused_before_its_claim() {
    let retry = corpus_rows("retry_classes");
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut rows = Rows::default();
    for (name, levels, want) in [
        (
            "128 levels",
            128,
            json!({"status": 400, "body": {"detail": "JSON object required"}}),
        ),
        ("127 levels", 127, expected(&retry["manager_unavailable"])),
    ] {
        let home = Home::new(Some(HUB_MACHINE_ID));
        let door = door(&home.path, unkeyed_resolver());
        let envelope_id = format!("n-1767225600000-fixture-depth-{levels}");
        let response = door
            .handle(
                hook_post(&envelope_id, &nested_envelope(levels), None),
                peer,
                false,
            )
            .await;
        rows.check(name, want, observe(response).await);
        if levels == 128 {
            assert!(
                !home.marker_path(&envelope_id).exists(),
                "{name}: the refused envelope was claimed"
            );
        }
    }
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

// Red 2b-seam: rows Python recorded over a synthetic adapter. A scripted binding of the
// adapter execution port stands in for the CLI adapter, so each row also asserts how many
// times the door ran it (the corpus's adapter_calls).

/// One scripted adapter outcome.
enum Step {
    Fail(AdapterExecutionError),
    /// Answers only after `Duration`, past any short adapter deadline.
    Stall(Duration),
    /// Signals `started`, then runs until the test opens the gate.
    Gated(Arc<Gate>),
    /// Releases the session's admission, as the rule pass does before an external wait,
    /// then runs as `Gated`.
    ReleaseThenGated(Arc<Gate>),
    /// Answers with this exact outcome, evaluated flag included.
    Outcome(AdapterOutcome),
    /// Runs as `Gated`, then answers with this exact outcome.
    GatedOutcome(Arc<Gate>, AdapterOutcome),
    /// Runs as `Gated`, then fails with this error.
    GatedFail(Arc<Gate>, AdapterExecutionError),
}

/// A worker the test holds open: it answers `{"continue": true}`, or fails when `fails`.
#[derive(Default)]
struct Gate {
    started: Notify,
    release: Notify,
    fails: bool,
}

impl Gate {
    fn new(fails: bool) -> Arc<Self> {
        Arc::new(Self {
            fails,
            ..Self::default()
        })
    }

    /// Waits a bounded time, so a red door that never runs the adapter fails instead of hanging.
    async fn wait_started(&self) {
        tokio::time::timeout(BOUND, self.started.notified())
            .await
            .expect("the gated worker never started");
    }

    fn open(&self) {
        self.release.notify_one();
    }
}

/// The longest any red wait may take before it fails.
const BOUND: Duration = Duration::from_secs(10);

/// Answers deliveries in order from its script, then `{"continue": true}`; counts every run.
struct ScriptedAdapter {
    calls: AtomicUsize,
    script: Mutex<VecDeque<Step>>,
    /// The admitted envelope header and platform session of each delivery, in run order.
    seen: Mutex<Vec<(Option<String>, Option<String>)>>,
    /// The `source_event_id` each delivery's adapter view carries, in run order.
    events: Mutex<Vec<Option<String>>>,
    /// The session and machine of each delivery's verified agent, in run order.
    agents: Mutex<Vec<Option<(String, String)>>>,
    /// The hub machine each delivery's admission read, in run order.
    hubs: Mutex<Vec<Option<uuid::Uuid>>>,
}

impl ScriptedAdapter {
    fn new(steps: impl IntoIterator<Item = Step>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            script: Mutex::new(steps.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            agents: Mutex::new(Vec::new()),
            hubs: Mutex::new(Vec::new()),
        })
    }

    fn hubs(&self) -> Vec<Option<uuid::Uuid>> {
        self.hubs.lock().expect("the hubs").clone()
    }

    fn events(&self) -> Vec<Option<String>> {
        self.events.lock().expect("the source events").clone()
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<(Option<String>, Option<String>)> {
        self.seen.lock().expect("the deliveries").clone()
    }
}

/// `{"continue": true}`, with the scripted rule pass reaching its verdict.
fn continue_answer() -> AdapterOutcome {
    let mut response = Map::new();
    response.insert("continue".into(), Value::Bool(true));
    AdapterOutcome {
        response,
        evaluated: true,
        credential: None,
        hold: None,
        notice: None,
    }
}

impl AdapterExecution for ScriptedAdapter {
    fn execute(
        &self,
        delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let event = delivery
            .adapter_delivery()
            .input_data
            .get("source_event_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.events.lock().expect("the source events").push(event);
        let agent = delivery
            .verified_agent
            .map(|claims| (claims.session_id, claims.machine_id));
        self.agents.lock().expect("the agents").push(agent);
        self.hubs.lock().expect("the hubs").push(delivery.hub);
        self.seen
            .lock()
            .expect("the deliveries")
            .push((delivery.admitted_header, delivery.platform_session_id));
        let mut admission = delivery.admission;
        let step = self.script.lock().expect("the script").pop_front();
        Box::pin(async move {
            match step {
                None => Ok(continue_answer()),
                Some(Step::Fail(error)) => Err(error),
                Some(Step::Outcome(outcome)) => Ok(outcome),
                Some(Step::GatedOutcome(gate, outcome)) => {
                    gate.started.notify_one();
                    gate.release.notified().await;
                    Ok(outcome)
                }
                Some(Step::GatedFail(gate, error)) => {
                    gate.started.notify_one();
                    gate.release.notified().await;
                    Err(error)
                }
                Some(Step::Stall(delay)) => {
                    tokio::time::sleep(delay).await;
                    Ok(continue_answer())
                }
                Some(Step::ReleaseThenGated(gate)) => {
                    admission.release();
                    gate.started.notify_one();
                    gate.release.notified().await;
                    Ok(continue_answer())
                }
                Some(Step::Gated(gate)) => {
                    gate.started.notify_one();
                    gate.release.notified().await;
                    if gate.fails {
                        Err(AdapterExecutionError::Failed {
                            message: "synthetic worker failure".into(),
                        })
                    } else {
                        Ok(continue_answer())
                    }
                }
            }
        })
    }
}

/// A hooks-Native door whose adapter execution port is `adapter`, with `values` published.
pub(crate) fn scripted_door(
    home: &Path,
    adapter: Arc<impl AdapterExecution + 'static>,
    values: Value,
) -> FrontDoor {
    scripted_door_with(home, adapter, values, ContextExtensions::new())
}

/// A [`scripted_door`] whose context also carries `extensions`.
fn scripted_door_with(
    home: &Path,
    adapter: Arc<impl AdapterExecution + 'static>,
    values: Value,
    mut extensions: ContextExtensions,
) -> FrontDoor {
    extensions.insert(AdapterExecutionPort(adapter));
    let Value::Object(values) = values else {
        panic!("config values must be an object");
    };
    door_with(
        home,
        unkeyed_resolver(),
        DoorParts {
            extensions,
            config: Some(ConfigEpoch {
                revision: 1,
                active_values: Arc::new(values),
            }),
            ..DoorParts::default()
        },
    )
}

/// A row's status and body plus the adapter runs seen so far.
async fn observe_with_calls(response: Response<Body>, adapter: &ScriptedAdapter) -> Value {
    with_adapter_calls(observe(response).await, adapter)
}

fn with_adapter_calls(mut observed: Value, adapter: &ScriptedAdapter) -> Value {
    observed["adapter_calls"] = json!(adapter.calls());
    observed
}

/// The three adapter-raised retry classes: each answers 503 retry and runs the adapter once.
/// `preflight_timeout` is held with the AGY rows, so the counts start at the adapter timeout.
#[tokio::test]
async fn adapter_retry_classes_answer_retry() {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([
        Step::Stall(Duration::from_secs(5)),
        Step::Fail(AdapterExecutionError::AgentRunIdentityPending {
            reason: "synthetic identity pending".into(),
        }),
        Step::Fail(AdapterExecutionError::DaemonNotReady {
            reason: "synthetic daemon start".into(),
        }),
    ]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 0.2}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut rows = Rows::default();
    for name in [
        "adapter_timeout",
        "agent_run_identity_pending",
        "daemon_not_ready",
    ] {
        let body = envelope(HUB_MACHINE_ID, json!("Notification"));
        let envelope_id = format!("n-1767225600000-fixture-retry-{name}");
        let response = door
            .handle(hook_post(&envelope_id, &body, None), peer, false)
            .await;
        rows.check(
            name,
            retry[name].clone(),
            observe_with_calls(response, &adapter).await,
        );
    }
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

/// A rule pass that runs out of time answers the adapter timeout's retry and releases the
/// claim, so the same envelope runs again (hooks.py:757-826).
#[tokio::test]
async fn a_rule_evaluation_timeout_answers_retry_and_releases_the_claim() {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let timed_out = || {
        Step::Fail(AdapterExecutionError::EvaluationTimedOut {
            message: "synthetic rule timeout".into(),
        })
    };
    let adapter = ScriptedAdapter::new([timed_out(), timed_out()]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Stop"));
    let mut rows = Rows::default();
    for (name, calls) in [("first", 1), ("redelivered", 2)] {
        let response = door
            .handle(
                hook_post("n-1767225600000-fixture-rule-timeout", &body, None),
                peer,
                false,
            )
            .await;
        rows.check(
            name,
            with_calls(&retry["adapter_timeout"], calls),
            observe_with_calls(response, &adapter).await,
        );
    }
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

/// An unavailable execution (a refused origin among them) releases the claim and records
/// no answer, so the same envelope runs again once the fault is repaired.
#[tokio::test]
async fn an_unavailable_execution_releases_the_claim_for_redelivery() {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([Step::Fail(AdapterExecutionError::Unavailable {
        message: "admitted machine unavailable".into(),
    })]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let envelope_id = "n-1767225600000-fixture-origin-refused";
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let refused = door
        .handle(hook_post(envelope_id, &body, None), peer, false)
        .await;
    assert_eq!(
        observe_with_calls(refused, &adapter).await,
        with_calls(&retry["manager_unavailable"], 1)
    );
    assert!(
        !home.marker_path(envelope_id).exists(),
        "an unavailable execution records no terminal answer"
    );
    let repaired = door
        .handle(hook_post(envelope_id, &body, None), peer, false)
        .await;
    assert_eq!(
        observe_with_calls(repaired, &adapter).await,
        json!({"status": 200, "body": {"continue": true}, "adapter_calls": 2}),
        "the released claim lets the redelivery run"
    );
}

/// Execution receives the hub machine id admission compared the envelope with, read once at
/// admission: a later rewrite of the file reaches only the deliveries admitted after it.
#[tokio::test]
async fn admission_hands_execution_the_hub_it_read() {
    const REWRITTEN: &str = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1b";
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    for (envelope_id, machine) in [
        ("n-1767225600000-fixture-hub-first", HUB_MACHINE_ID),
        ("n-1767225600000-fixture-hub-rewritten", REWRITTEN),
    ] {
        std::fs::write(home.path.join("machine_id"), machine).expect("the hub machine id");
        let body = envelope(machine, json!("Notification"));
        let response = door
            .handle(hook_post(envelope_id, &body, None), peer, false)
            .await;
        assert_eq!(observe(response).await["status"], json!(200));
    }
    assert_eq!(
        adapter.hubs(),
        [HUB_MACHINE_ID, REWRITTEN]
            .map(|id| uuid::Uuid::parse_str(id).ok())
            .to_vec()
    );
}

/// Writes a processed STOP marker whose hold was recorded `age` ago.
fn stop_marker(home: &Home, envelope_id: &str, age: time::Duration) {
    let processed_at = (time::OffsetDateTime::now_utc() - age)
        .format(&time::format_description::well_known::Rfc3339)
        .expect("an RFC 3339 time");
    let marker = json!({
        "envelope_id": envelope_id,
        "status": "processed",
        "hook_type": "Stop",
        "processed_at": processed_at,
        "response": {"decision": "block", "reason": "synthetic stop hold"},
    });
    std::fs::write(home.marker_path(envelope_id), marker.to_string()).expect("the STOP marker");
}

/// A first delivery runs the adapter and its replay does not; a STOP hold past the replay
/// grace, or recorded before the stop epoch, is dropped and the adapter runs again.
#[tokio::test]
async fn adapter_runs_first_delivery_and_expired_stops() {
    let markers = corpus_rows("execute_markers");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let grace = "n-1767225600000-fixture-stop-grace";
    let epoch = "n-1767225600000-fixture-stop-epoch";
    stop_marker(&home, grace, time::Duration::seconds(120));
    stop_marker(&home, epoch, time::Duration::seconds(81));
    let adapter = ScriptedAdapter::new([]);
    let door = scripted_door(&home.path, Arc::clone(&adapter), json!({}));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut rows = Rows::default();
    for (name, envelope_id, hook_type) in [
        (
            "first_delivery",
            "n-1767225600000-fixture-terminal",
            "Notification",
        ),
        (
            "duplicate_terminal_response",
            "n-1767225600000-fixture-terminal",
            "Notification",
        ),
        ("stop_grace_elapsed", grace, "Stop"),
        ("stop_before_epoch", epoch, "Stop"),
    ] {
        if name == "stop_before_epoch" {
            home.ledger()
                .bump_stop_epoch(Some(
                    time::OffsetDateTime::now_utc() - time::Duration::seconds(80),
                ))
                .await
                .expect("the stop epoch");
        }
        let body = envelope(HUB_MACHINE_ID, json!(hook_type));
        let response = door
            .handle(hook_post(envelope_id, &body, None), peer, false)
            .await;
        rows.check(
            name,
            markers[name].clone(),
            observe_with_calls(response, &adapter).await,
        );
    }
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

const SESSION_HEADER: &str = "x-gobby-session-id";

/// A hook post that names its platform session, so the door admits it per session. It carries
/// what ghook sends for a bound caller: the session's own token as the bearer, the session it
/// names and its project.
pub(crate) fn session_post(envelope_id: &str, body: &Value, session: &str) -> Request<Body> {
    minted_post(envelope_id, body, session, HUB_MACHINE_ID)
}

/// A [`session_post`] whose token was minted on `machine`.
fn minted_post(envelope_id: &str, body: &Value, session: &str, machine: &str) -> Request<Body> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock after the epoch")
        .as_secs();
    let now = i64::try_from(now).expect("seconds that fit an i64");
    let token = mint_session_token(&*SIGNING_KEY, session, PROJECT_ID, machine, now, 3600);
    let mut request = hook_post(envelope_id, body, Some(&token));
    let headers = request.headers_mut();
    headers.insert(
        SESSION_HEADER,
        HeaderValue::from_str(session).expect("a session header"),
    );
    headers.insert(PROJECT_HEADER, HeaderValue::from_static(PROJECT_ID));
    request
}

/// A recorded row's status and body, with the adapter call count this sequence expects.
fn with_calls(row: &Value, calls: usize) -> Value {
    json!({"status": row["status"], "body": row["body"], "adapter_calls": calls})
}

/// Redelivers `envelope_id` while the door answers 409 processing, then returns the answer
/// that follows; bounded so a lease that is never finalized fails the test.
async fn redeliver_until_settled(
    door: &FrontDoor,
    envelope_id: &str,
    session: &str,
    adapter: &ScriptedAdapter,
) -> Value {
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let processing = corpus_rows("execute_markers")["processing"].clone();
    let deadline = tokio::time::Instant::now() + BOUND;
    loop {
        let body = envelope(HUB_MACHINE_ID, json!("Notification"));
        let response = door
            .handle(session_post(envelope_id, &body, session), peer, false)
            .await;
        let observed = observe(response).await;
        if observed["status"] != processing["status"] || observed["body"] != processing["body"] {
            return with_adapter_calls(observed, adapter);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{envelope_id} stayed processing after its worker exited"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One admitted delivery reaches the bound adapter once, carrying its envelope id and session.
#[tokio::test]
async fn forced_native_admission_runs_adapter() {
    let markers = corpus_rows("execute_markers");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 5.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let envelope_id = "n-1767225600000-fixture-forced-native";
    let session = "synthetic-forced-native-session";
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let response = door
        .handle(session_post(envelope_id, &body, session), peer, false)
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        markers["first_delivery"],
        "the first delivery runs the adapter once"
    );
    assert_eq!(
        adapter.seen(),
        vec![(Some(envelope_id.to_owned()), Some(session.to_owned()))],
        "the adapter receives the admitted envelope id and platform session"
    );
}

/// Only a verified agent token names the delivery's agent. The payload names another session
/// in every case, and neither it, break-glass nor an API key supplies one.
#[tokio::test]
async fn a_delivery_carries_only_the_agent_its_token_proves() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 5.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let session = "synthetic-agent-session";
    let body = |machine: &str| {
        let mut body = envelope(machine, json!("Notification"));
        body["input_data"]["session_id"] = json!("synthetic-payload-session");
        body
    };
    for request in [
        session_post(
            "n-1767225600000-agent-token",
            &body(HUB_MACHINE_ID),
            session,
        ),
        hook_post("n-1767225600000-agent-none", &body(HUB_MACHINE_ID), None),
        hook_post(
            "n-1767225600000-agent-key",
            &body(REMOTE_MACHINE_ID),
            Some(&known_key()),
        ),
    ] {
        let response = door.handle(request, peer, false).await;
        assert_eq!(response.status(), 200);
    }
    assert_eq!(
        *adapter.agents.lock().expect("the agents"),
        [
            Some((session.to_owned(), HUB_MACHINE_ID.to_owned())),
            None,
            None
        ]
    );
}

/// A token minted on another machine is refused before the claim and the adapter, whichever
/// machine the envelope names.
#[tokio::test]
async fn a_token_minted_on_another_machine_is_refused() {
    let refused = with_calls(&corpus_rows("execute_markers")["machine_mismatch"], 0);
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 5.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut rows = Rows::default();
    // The node's own name goes first: an adapter call is counted from the first one on.
    for (name, machine) in [
        ("names_its_node", REMOTE_MACHINE_ID),
        ("names_the_hub", HUB_MACHINE_ID),
    ] {
        let envelope_id = format!("n-1767225600000-minted-{name}");
        let body = envelope(machine, json!("Notification"));
        let request = minted_post(
            &envelope_id,
            &body,
            "synthetic-node-session",
            REMOTE_MACHINE_ID,
        );
        let response = door.handle(request, peer, false).await;
        let mut got = observe_with_calls(response, &adapter).await;
        got["claimed"] = json!(home.marker_path(&envelope_id).exists());
        let mut want = refused.clone();
        want["claimed"] = json!(false);
        rows.check(name, want, got);
    }
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

/// A worker that outlives its request keeps the envelope lease past the lease TTL, then one
/// finalizer settles it: a completed worker's answer replays, a failed worker's claim is
/// released and the next delivery runs again.
#[tokio::test]
async fn late_worker_keeps_then_finalizes_lease() {
    let markers = corpus_rows("execute_markers");
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let completes = Gate::new(false);
    let fails = Gate::new(true);
    let adapter = ScriptedAdapter::new([
        Step::Gated(Arc::clone(&completes)),
        Step::Gated(Arc::clone(&fails)),
    ]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 0.2}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));

    let kept = "n-1767225600000-fixture-late-kept";
    let kept_session = "synthetic-late-kept-session";
    let response = door
        .handle(session_post(kept, &body, kept_session), peer, false)
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        retry["adapter_timeout"],
        "the request departs at its deadline"
    );
    completes.wait_started().await;
    // Past the lease TTL the live worker still owns the envelope, so nothing reclaims it:
    // the reclaim check a redelivery makes is run with its clock a second past the TTL.
    let past_ttl = time::OffsetDateTime::now_utc()
        + Duration::from_secs_f64(ENVELOPE_PROCESSING_LEASE_TTL_SECONDS + 1.0);
    let ledger = home.ledger();
    assert!(
        ledger
            .is_active(kept, Some(past_ttl))
            .await
            .expect("the marker read"),
        "past the lease TTL the live worker's claim is still active"
    );
    assert!(
        !ledger
            .clear_stale(kept, Some(past_ttl))
            .await
            .expect("the reclaim check"),
        "past the lease TTL nothing reclaims the live worker's envelope"
    );
    let response = door
        .handle(session_post(kept, &body, kept_session), peer, false)
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&markers["processing"], 1),
        "a redelivery during the late worker finds the lease held"
    );
    completes.open();
    assert_eq!(
        redeliver_until_settled(&door, kept, kept_session, &adapter).await,
        with_calls(&markers["duplicate_terminal_response"], 1),
        "the finalizer records the late worker's answer for replay"
    );

    let released = "n-1767225600000-fixture-late-released";
    let released_session = "synthetic-late-released-session";
    let response = door
        .handle(session_post(released, &body, released_session), peer, false)
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&retry["adapter_timeout"], 2),
        "the failing worker's request departs at its deadline"
    );
    fails.wait_started().await;
    fails.open();
    assert_eq!(
        redeliver_until_settled(&door, released, released_session, &adapter).await,
        with_calls(&markers["first_delivery"], 3),
        "the finalizer releases a failed worker's claim, so the redelivery runs again"
    );
}

/// A claim queued behind its session's holder keeps renewing while it waits, and a claim
/// lost while queued is never dispatched: the hook answers as the duplicate it now is.
#[tokio::test]
async fn queued_claim_renews_and_lost_claim_never_dispatches() {
    let markers = corpus_rows("execute_markers");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let ledger = home.ledger();
    let holder = Gate::new(false);
    let adapter = ScriptedAdapter::new([Step::Gated(Arc::clone(&holder))]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 30.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let session = "synthetic-queued-claim-session";
    let held = "n-1767225600000-fixture-queued-holder";
    let queued = "n-1767225600000-fixture-queued-claim";

    let holding = door.handle(session_post(held, &body, session), peer, false);
    let waiting = async {
        holder.wait_started().await;
        let queued_hook = door.handle(session_post(queued, &body, session), peer, false);
        let steal = async {
            let deadline = tokio::time::Instant::now() + BOUND;
            let renewed = loop {
                let marker = ledger.marker(queued).await.expect("the queued marker read");
                if let Some(marker) = marker
                    && marker["renewed_at"] != marker["claimed_at"]
                {
                    break marker;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the queued claim never renewed while it waited for admission"
                );
                // test-quality: allow SLEEP_IN_TEST -- a poll for the marker file the renewal writes on a blocking thread; there is no change wait on it
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            assert_eq!(
                adapter.calls(),
                1,
                "the queued hook still waits for its session"
            );
            let token = renewed["owner_token"]
                .as_str()
                .expect("the queued owner token");
            assert!(
                ledger.release(queued, token).await.expect("the release"),
                "the queued claim is released out from under it"
            );
            assert!(
                ledger.claim(queued).await.expect("the claim").is_some(),
                "another owner takes the envelope"
            );
            holder.open();
        };
        tokio::join!(queued_hook, steal).0
    };
    let (_, response) = tokio::join!(holding, waiting);
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&markers["processing"], 1),
        "a hook whose claim was lost while queued answers as a duplicate and never runs"
    );
}

/// A request dropped while its worker runs leaves the worker the one finalizer, which
/// records the worker's answer for replay.
#[tokio::test]
async fn cancelled_request_leaves_worker_one_finalizer() {
    let markers = corpus_rows("execute_markers");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let gate = Gate::new(false);
    let adapter = ScriptedAdapter::new([Step::Gated(Arc::clone(&gate))]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 30.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let cancelled = "n-1767225600000-fixture-cancelled-request";
    let session = "synthetic-cancelled-request-session";

    // The select drops the request future once its worker runs: the client went away.
    tokio::select! {
        _ = door.handle(session_post(cancelled, &body, session), peer, false) => {
            panic!("the gated request answered before its worker was released")
        }
        () = gate.wait_started() => {}
    }
    gate.open();
    assert_eq!(
        redeliver_until_settled(&door, cancelled, session, &adapter).await,
        with_calls(&markers["duplicate_terminal_response"], 1),
        "the dropped request's worker records its answer for replay"
    );
}

/// A wedged worker holds its session's admission until it has outlived two adapter
/// timeouts; then the watchdog abandons it and the session's next hook is admitted.
#[tokio::test]
async fn wedged_holder_abandoned_after_two_timeouts_admits_next_hook() {
    let markers = corpus_rows("execute_markers");
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let wedged = Gate::new(false);
    let adapter = ScriptedAdapter::new([Step::Gated(Arc::clone(&wedged))]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 0.2}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let session = "synthetic-wedged-session";
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));

    let response = door
        .handle(
            session_post("n-1767225600000-fixture-wedged", &body, session),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        retry["adapter_timeout"],
        "the wedged worker's request departs at its deadline"
    );
    wedged.wait_started().await;

    // The wedged worker still holds the slot, so the next hook waits out its own
    // deadline in admission and never reaches the adapter.
    let response = door
        .handle(
            session_post("n-1767225600000-fixture-wedged-queued", &body, session),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&retry["adapter_timeout"], 1),
        "a hook queued behind the wedged holder times out in admission"
    );

    // Once the holder has outlived two timeouts the watchdog abandons it. Python's watchdog
    // ticks every 5 s; BOUND covers that cadence.
    let deadline = tokio::time::Instant::now() + BOUND;
    let mut attempt = 0;
    let admitted = loop {
        attempt += 1;
        let envelope_id = format!("n-1767225600000-fixture-wedged-next-{attempt}");
        let response = door
            .handle(session_post(&envelope_id, &body, session), peer, false)
            .await;
        let observed = observe_with_calls(response, &adapter).await;
        if observed["status"] != retry["adapter_timeout"]["status"]
            || observed["body"] != retry["adapter_timeout"]["body"]
        {
            break observed;
        }
        assert_eq!(
            observed["adapter_calls"],
            json!(1),
            "no queued hook reaches the adapter while the holder is wedged"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "the wedged holder was never abandoned"
        );
    };
    assert_eq!(
        admitted,
        with_calls(&markers["first_delivery"], 2),
        "the next hook is admitted once the wedged holder is abandoned"
    );

    // The abandoned worker exiting later releases nothing twice; the session keeps admitting.
    wedged.open();
    let response = door
        .handle(
            session_post("n-1767225600000-fixture-wedged-final", &body, session),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&markers["first_delivery"], 3),
        "the session admits again after the abandoned worker exits"
    );
}

/// The rule pass may give up its session's admission before an external wait (Python's
/// `release_session_admission_for_external_wait`, adapter_execution.py:70-74): the session's
/// next hook is admitted while the first worker still runs.
#[tokio::test]
async fn early_release_admits_next_same_session_hook() {
    let markers = corpus_rows("execute_markers");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let first = Gate::new(false);
    let adapter = ScriptedAdapter::new([Step::ReleaseThenGated(Arc::clone(&first))]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 2.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let session = "synthetic-early-release-session";

    let running = door.handle(
        session_post(
            "n-1767225600000-fixture-early-release-first",
            &body,
            session,
        ),
        peer,
        false,
    );
    let next = async {
        first.wait_started().await;
        let response = door
            .handle(
                session_post("n-1767225600000-fixture-early-release-next", &body, session),
                peer,
                false,
            )
            .await;
        let observed = observe_with_calls(response, &adapter).await;
        first.open();
        observed
    };
    let (_, observed) = tokio::join!(running, next);
    assert_eq!(
        observed,
        with_calls(&markers["first_delivery"], 2),
        "an early release admits the session's next hook while the first worker still runs"
    );
}

/// A worker that gave up its admission early releases nothing again when it ends (Python
/// guards `end_worker_admission` under a lock, adapter_execution.py:344-356): the hook
/// admitted in its place keeps the slot, and a third hook queues behind it.
#[tokio::test]
async fn early_release_then_worker_end_releases_nothing_twice() {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let first = Gate::new(false);
    let second = Gate::new(false);
    let adapter = ScriptedAdapter::new([
        Step::ReleaseThenGated(Arc::clone(&first)),
        Step::Gated(Arc::clone(&second)),
    ]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 1.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let session = "synthetic-early-release-once-session";
    let first_done = Notify::new();

    let running = async {
        let response = door
            .handle(
                session_post("n-1767225600000-fixture-release-once-first", &body, session),
                peer,
                false,
            )
            .await;
        first_done.notify_one();
        response
    };
    let rest = async {
        first.wait_started().await;
        let holding = door.handle(
            session_post(
                "n-1767225600000-fixture-release-once-second",
                &body,
                session,
            ),
            peer,
            false,
        );
        let third = async {
            assert!(
                tokio::time::timeout(BOUND, second.wait_started())
                    .await
                    .is_ok(),
                "the hook admitted after an early release runs while the first worker runs"
            );
            first.open();
            first_done.notified().await;
            let response = door
                .handle(
                    session_post("n-1767225600000-fixture-release-once-third", &body, session),
                    peer,
                    false,
                )
                .await;
            let observed = observe_with_calls(response, &adapter).await;
            second.open();
            observed
        };
        tokio::join!(holding, third).1
    };
    let (_, observed) = tokio::join!(running, rest);
    assert_eq!(
        observed,
        with_calls(&retry["adapter_timeout"], 2),
        "the early-released worker's end releases nothing twice: the third hook queues"
    );
}

/// A worker that gave up its admission early is never counted as abandoned (Python keeps
/// the abandoned-worker accounting apart from the admission release,
/// adapter_execution.py:354-356): a hook wedged after it is still abandoned after two
/// timeouts and the session admits its next hook.
#[tokio::test]
async fn early_release_leaves_abandoned_worker_count_unchanged() {
    let markers = corpus_rows("execute_markers");
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let released = Gate::new(false);
    let wedged = Gate::new(false);
    let adapter = ScriptedAdapter::new([
        Step::ReleaseThenGated(Arc::clone(&released)),
        Step::Gated(Arc::clone(&wedged)),
    ]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 0.2}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let session = "synthetic-early-release-abandon-session";

    let response = door
        .handle(
            session_post(
                "n-1767225600000-fixture-release-abandon-first",
                &body,
                session,
            ),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        retry["adapter_timeout"],
        "the early-released worker's request departs at its deadline"
    );
    released.wait_started().await;

    let response = door
        .handle(
            session_post(
                "n-1767225600000-fixture-release-abandon-wedged",
                &body,
                session,
            ),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&retry["adapter_timeout"], 2),
        "the hook after an early release is admitted while the released worker still runs"
    );
    wedged.wait_started().await;

    let deadline = tokio::time::Instant::now() + BOUND;
    let mut attempt = 0;
    let admitted = loop {
        attempt += 1;
        let envelope_id = format!("n-1767225600000-fixture-release-abandon-next-{attempt}");
        let response = door
            .handle(session_post(&envelope_id, &body, session), peer, false)
            .await;
        let observed = observe_with_calls(response, &adapter).await;
        if observed["status"] != retry["adapter_timeout"]["status"]
            || observed["body"] != retry["adapter_timeout"]["body"]
        {
            break observed;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the wedged hook after an early release was never abandoned"
        );
    };
    assert_eq!(
        admitted,
        with_calls(&markers["first_delivery"], 3),
        "the early-released worker is not counted as abandoned: the wedged hook after it is"
    );

    released.open();
    wedged.open();
    let response = door
        .handle(
            session_post(
                "n-1767225600000-fixture-release-abandon-final",
                &body,
                session,
            ),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&markers["first_delivery"], 4),
        "the session admits again after both workers exit"
    );
}

const LIVE_HEADER: &str = "x-gobby-live-decision-id";
const VERDICT_HEADER: &str = "x-gobby-hook-verdict";

/// A live tool decision as ghook sends it: no envelope id, a live decision id and a session.
pub(crate) fn live_post(live_id: &str, body: &Value, session: &str) -> Request<Body> {
    let mut request = session_post("unused", body, session);
    let headers = request.headers_mut();
    headers.remove(ENVELOPE_HEADER);
    headers.insert(
        LIVE_HEADER,
        HeaderValue::from_str(live_id).expect("a live decision header"),
    );
    request
}

/// Status, body, verdict header and adapter calls of one answer.
async fn observe_verdict(response: Response<Body>, adapter: &ScriptedAdapter) -> Value {
    let verdict = response
        .headers()
        .get(VERDICT_HEADER)
        .map(|value| json!(value.to_str().expect("an ASCII verdict header")))
        .unwrap_or(Value::Null);
    let mut observed = observe_with_calls(response, adapter).await;
    observed["verdict"] = verdict;
    observed
}

/// Python's `_result_encodes_denial` (hook_responses.py:229-251).
fn encodes_denial(body: &Value) -> bool {
    let denies = |value: &Value, word: &str| {
        value
            .as_str()
            .is_some_and(|text| text.eq_ignore_ascii_case(word))
    };
    let output = &body["hookSpecificOutput"];
    body["continue"] == json!(false)
        || denies(&body["decision"], "block")
        || denies(&body["decision"], "deny")
        || denies(&body["permissionDecision"], "deny")
        || output["decision"]["behavior"] == json!("deny")
        || denies(&output["permissionDecision"], "deny")
}

fn outcome(response: Value, evaluated: bool) -> Step {
    let Value::Object(response) = response else {
        panic!("a scripted response must be an object");
    };
    Step::Outcome(AdapterOutcome {
        response,
        evaluated,
        credential: None,
        hold: None,
        notice: None,
    })
}

// ---------------------------------------------------------------------------
// Red A: the evaluated signal (its own commit)

/// A live decision answers only on an evaluated verdict: an unevaluated allow retries as
/// no_verdict, a denial binds whether or not the rule pass finished, and only live decisions
/// carry the verdict header (hooks.py:595-663).
#[tokio::test]
async fn live_decision_answers_only_an_evaluated_verdict() {
    let markers = corpus_rows("execute_markers");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let denial = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": "synthetic denial",
    }});
    let adapter = ScriptedAdapter::new([
        outcome(json!({"continue": true}), false),
        outcome(denial, false),
        outcome(json!({"continue": true}), true),
        outcome(json!({"continue": true}), false),
    ]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 5.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let session = "synthetic-live-decision-session";
    let decision = envelope(HUB_MACHINE_ID, json!("PreToolUse"));

    let response = door
        .handle(
            live_post("0b9c3f6e-2a71-4d8e-9f10-3c5b7a2d4e61", &decision, session),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_verdict(response, &adapter).await,
        json!({
            "status": 503,
            "body": {"status": "retry", "retry_kind": "no_verdict"},
            "adapter_calls": 1,
            "verdict": null,
        }),
        "an unevaluated allow retries as no_verdict"
    );

    let response = door
        .handle(
            live_post("1c8d4a7f-3b82-4e9f-a021-4d6c8b3e5f72", &decision, session),
            peer,
            false,
        )
        .await;
    let denied = observe_verdict(response, &adapter).await;
    assert_eq!(
        (
            &denied["status"],
            &denied["verdict"],
            &denied["adapter_calls"]
        ),
        (&json!(200), &json!("evaluated"), &json!(2)),
        "a denial binds before the rule pass finishes: {denied}"
    );
    assert!(
        encodes_denial(&denied["body"]),
        "the denial reaches the host: {denied}"
    );

    let response = door
        .handle(
            live_post("2d9e5b80-4c93-4fa0-b132-5e7d9c4f6083", &decision, session),
            peer,
            false,
        )
        .await;
    let allowed = observe_verdict(response, &adapter).await;
    assert_eq!(
        (
            &allowed["status"],
            &allowed["verdict"],
            &allowed["adapter_calls"]
        ),
        (&json!(200), &json!("evaluated"), &json!(3)),
        "an evaluated allow carries the verdict header: {allowed}"
    );
    assert!(
        !encodes_denial(&allowed["body"]),
        "an evaluated allow does not deny: {allowed}"
    );

    // An envelope delivery is not live: the flag neither retries nor marks it.
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let response = door
        .handle(
            session_post("n-1767225600000-fixture-not-live", &body, session),
            peer,
            false,
        )
        .await;
    let mut want = with_calls(&markers["first_delivery"], 4);
    want["verdict"] = Value::Null;
    assert_eq!(
        observe_verdict(response, &adapter).await,
        want,
        "an envelope delivery ignores the evaluated flag"
    );
}

/// Python names a live decision's delivery `live-<id>` (src/gobby/servers/routes/mcp/hooks.py:263)
/// and writes it as the adapter payload's `source_event_id` (:387-390), the carrier its
/// decision matches (:455; src/gobby/hooks/adapter_execution.py:51). A live decision has no
/// envelope id, so it keys no envelope operation; an envelope delivery keeps its own id.
#[tokio::test]
async fn a_live_decision_carries_its_delivery_id() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let adapter = ScriptedAdapter::new([outcome(json!({"continue": true}), true)]);
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 5.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let session = "synthetic-live-carrier-session";
    let live_id = "3eaf6c91-5da4-4b01-8c43-6f8ead50a194";
    let envelope_id = "n-1767225600000-fixture-live-carrier";

    let decision = envelope(HUB_MACHINE_ID, json!("PreToolUse"));
    let response = door
        .handle(live_post(live_id, &decision, session), peer, false)
        .await;
    let live = observe_verdict(response, &adapter).await;
    assert_eq!(
        (&live["status"], &live["verdict"]),
        (&json!(200), &json!("evaluated")),
        "{live}"
    );
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let response = door
        .handle(session_post(envelope_id, &body, session), peer, false)
        .await;
    let enveloped = observe_verdict(response, &adapter).await;
    assert_eq!(enveloped["status"], json!(200), "{enveloped}");

    assert_eq!(
        adapter.seen(),
        vec![
            (None, Some(session.to_owned())),
            (Some(envelope_id.to_owned()), Some(session.to_owned())),
        ],
        "only the envelope delivery is admitted under an envelope id"
    );
    assert_eq!(
        adapter.events(),
        vec![
            Some(format!("live-{live_id}")),
            Some(envelope_id.to_owned()),
        ],
        "the adapter sees each delivery's own id as its source event"
    );
}

/// The door's answer that the hook client denies a tool or a permission on, whether or not Gobby
/// spawned the session (crates/ghook/src/dispatch.rs).
fn denied_by_the_client() -> Value {
    let mut answer = with_calls(&corpus_rows("retry_classes")["manager_unavailable"], 1);
    answer["verdict"] = Value::Null;
    answer
}

/// Every source and hook name on which the hook client decides (crates/ghook/src/decision.rs,
/// `DecisionHook::for_hook`). None of them ever gets `adapter_timeout`, on which the client of a
/// session nobody spawned runs the tool: not when the worker misses its deadline, and not when
/// the rule evaluation times out. RED: both answers are `adapter_timeout`.
#[tokio::test]
async fn no_hook_the_client_decides_on_gets_an_adapter_timeout() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    for (source, hook_type) in [
        ("claude", "PreToolUse"),
        ("claude", "pre-tool-use"),
        ("codex", "PreToolUse"),
        ("grok", "PreToolUse"),
        ("grok", "pre_tool_use"),
        ("agy", "PreToolUse"),
        ("agy", "pre_tool_use"),
        ("droid", "PreToolUse"),
        ("claude", "PermissionRequest"),
        ("claude", "permission-request"),
        ("codex", "PermissionRequest"),
    ] {
        for (late, step) in [
            ("worker", Step::Stall(Duration::from_secs(5))),
            (
                "rules",
                Step::Fail(AdapterExecutionError::EvaluationTimedOut {
                    message: "synthetic rule timeout".into(),
                }),
            ),
        ] {
            let adapter = ScriptedAdapter::new([step]);
            let door = scripted_door(
                &home.path,
                Arc::clone(&adapter),
                json!({"hooks.adapter_timeout": 0.2, "hooks.blocking_call_reserve": 0.0}),
            );
            let mut body = envelope(HUB_MACHINE_ID, json!(hook_type));
            body["source"] = json!(source);
            let live = Uuid::new_v4().to_string();
            let session = format!("synthetic-late-{source}-{hook_type}-{late}");
            let response = door
                .handle(live_post(&live, &body, &session), peer, false)
                .await;
            assert_eq!(
                observe_verdict(response, &adapter).await,
                denied_by_the_client(),
                "{source} {hook_type}, late {late}"
            );
        }
    }
}

/// The daemon's half of ruling 44's timeout contract. A timed-out decision gets the same
/// refusal whatever the seat: the door sees no spawned flag, and the adapter timeout would let
/// the client of a session nobody spawned run the tool. An
/// observer never blocks, and a response-capable Stop retries. Every answer arrives near the
/// deadline while the stalled worker keeps running.
#[tokio::test]
async fn decision_timeouts_split_by_spawn_and_observers_never_block() {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let stall = || Step::Stall(Duration::from_secs(5));
    let adapter = ScriptedAdapter::new([stall(), stall()]);
    // No reserve: the default is longer than this timeout and would refuse the decision at once.
    let door = scripted_door(
        &home.path,
        Arc::clone(&adapter),
        json!({"hooks.adapter_timeout": 0.2, "hooks.blocking_call_reserve": 0.0}),
    );
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    // Well under the 5 s stall: an answer past it waited on the worker.
    let prompt = Duration::from_secs(2);

    let decision = envelope(HUB_MACHINE_ID, json!("PreToolUse"));
    let started = tokio::time::Instant::now();
    let response = door
        .handle(
            live_post(
                "3e0f6c91-5da4-40b1-8243-6f8e0d5a7194",
                &decision,
                "synthetic-timeout-decision-session",
            ),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_verdict(response, &adapter).await,
        denied_by_the_client(),
        "a timed-out decision is refused with no verdict, the same for every seat"
    );
    assert!(
        started.elapsed() < prompt,
        "the decision answered at its deadline"
    );

    // An observer without the response capability cannot retry. It is below the capability
    // floor, so it answers gracefully before admission and the adapter never runs for it.
    let mut observer = envelope(HUB_MACHINE_ID, json!("PostToolUse"));
    observer
        .as_object_mut()
        .expect("an envelope object")
        .remove("response_capability");
    let started = tokio::time::Instant::now();
    let response = door
        .handle(
            hook_post("n-1767225600000-fixture-timeout-observer", &observer, None),
            peer,
            false,
        )
        .await;
    let observed = observe_with_calls(response, &adapter).await;
    assert_eq!(
        (&observed["status"], &observed["adapter_calls"]),
        (&json!(200), &json!(1)),
        "an observer below the floor answers without the adapter: {observed}"
    );
    assert!(
        !encodes_denial(&observed["body"]),
        "an observer never blocks: {observed}"
    );
    assert!(
        started.elapsed() < prompt,
        "the observer answered at its deadline"
    );

    // Stop with the response capability retries; the Stop row without it is owed (plan-drift).
    let stop = envelope(HUB_MACHINE_ID, json!("Stop"));
    let started = tokio::time::Instant::now();
    let response = door
        .handle(
            hook_post("n-1767225600000-fixture-timeout-stop", &stop, None),
            peer,
            false,
        )
        .await;
    assert_eq!(
        observe_with_calls(response, &adapter).await,
        with_calls(&retry["adapter_timeout"], 2),
        "a response-capable Stop retries at its deadline"
    );
    assert!(
        started.elapsed() < prompt,
        "the Stop answered at its deadline"
    );
}
