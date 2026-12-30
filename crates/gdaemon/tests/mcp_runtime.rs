//! The native gateway's runtime start.
//!
//! A listener builds its gateway state once, through `mcp::runtime::start`: it reads the
//! configuration epoch once, reads this node's Tailscale name once on a blocking thread
//! and only for a native mount with `/mcp` exposed, keeps the host policy it built across
//! later configuration publishes, and runs the session table's cleanup task only for as
//! long as the runtime lives.
//!
//! [`ContextHandles`] is how every gateway test builds a family context: it starts the
//! runtime over a context and installs the result as that context's extension.
//! [`host_policy_at_start`] is how every gateway test gets a host policy: the one the
//! runtime builds when it starts.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use axum::body::Body;
use axum::http::Response;
use axum::http::request::Parts;
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::family::{
    BackendStatus, ConfigEpoch, ConfigEpochPublisher, ContextParts, DegradedServices,
    Extensions as ContextExtensions, FamilyContext, FramePublisher, PublishRefused, config_channel,
};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::guards::HostPolicy;
use gobby_daemon::mcp::runtime::{NativeRuntime, NodeNameRead, start};
use gobby_daemon::mcp::session::OwnerKey;
use gobby_daemon::mcp::surface::GatewayMount;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

/// The bind host every gateway test listens on (the bootstrap default).
pub(crate) const BIND: &str = "127.0.0.1";

/// The node name a fake Tailscale read answers.
const NODE: &str = "tailnode.example.test";

/// A host the configuration admits.
const LISTED: &str = "listed.example.test";

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// The handles a family context is built over, kept so that a context holding the
/// runtime can be built over the same channels the runtime was started from.
pub(crate) struct ContextHandles {
    backend: Option<watch::Receiver<BackendStatus>>,
    config_publisher: Arc<ConfigEpochPublisher>,
    config: watch::Receiver<ConfigEpoch>,
    pub(crate) serve_pool: Option<Arc<gobby_core::postgres_pool::Pool>>,
    pub(crate) home: PathBuf,
}

impl ContextHandles {
    /// Handles over `backend` and a configuration channel seeded with `epoch`.
    pub(crate) fn new(backend: Option<watch::Receiver<BackendStatus>>, epoch: ConfigEpoch) -> Self {
        let (config_publisher, config) = config_channel(epoch);
        Self {
            backend,
            config_publisher,
            config,
            serve_pool: None,
            home: PathBuf::new(),
        }
    }

    /// A family context over these handles holding `extensions`.
    pub(crate) fn context(&self, extensions: ContextExtensions) -> FamilyContext {
        FamilyContext::new(ContextParts {
            publisher: Arc::new(NoFrames),
            backend: self.backend.clone(),
            lease: None,
            budget: None,
            serve_pool: self.serve_pool.clone(),
            config: self.config.clone(),
            home: self.home.clone(),
            degraded: DegradedServices::default(),
            config_publisher: Arc::clone(&self.config_publisher),
            startup: None,
            extensions,
        })
    }

    /// Starts the native runtime of a [`BIND`] listener under `mount` over a context holding
    /// `extensions`, and returns a context over the same handles that holds `extensions`
    /// and the runtime.
    pub(crate) async fn install(
        &self,
        mut extensions: ContextExtensions,
        mount: GatewayMount,
        node_name: NodeNameRead,
    ) -> FamilyContext {
        let runtime = start(&self.context(extensions.clone()), BIND, mount, node_name).await;
        extensions.insert(runtime);
        self.context(extensions)
    }
}

/// A node-name read that never finds a name.
pub(crate) fn no_node_name() -> NodeNameRead {
    Arc::new(|| None)
}

/// The host policy the native runtime of a listener bound to `bind_host` builds when it
/// starts over configuration `values`, with the node name read as `node_name`. Tests get a
/// [`HostPolicy`] only this way.
pub(crate) async fn host_policy_at_start(
    bind_host: &str,
    values: Value,
    node_name: Option<&'static str>,
) -> Option<HostPolicy> {
    let handles = ContextHandles::new(None, epoch(1, values));
    let read: NodeNameRead = Arc::new(move || node_name.map(str::to_owned));
    let runtime = start(
        &handles.context(ContextExtensions::new()),
        bind_host,
        GatewayMount::Native,
        read,
    )
    .await;
    runtime.host_policy().cloned()
}

/// [`host_policy_at_start`] for a synchronous test, on a runtime of its own.
pub(crate) fn host_policy_at_start_blocking(
    bind_host: &str,
    values: Value,
    node_name: Option<&'static str>,
) -> Option<HostPolicy> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a test runtime")
        .block_on(host_policy_at_start(bind_host, values, node_name))
}

/// A node-name read that answers [`NODE`] and records the thread of each read.
fn counted_node_name(reads: &Arc<Mutex<Vec<ThreadId>>>) -> NodeNameRead {
    let reads = Arc::clone(reads);
    Arc::new(move || {
        reads
            .lock()
            .expect("node-name reads")
            .push(std::thread::current().id());
        Some(NODE.to_owned())
    })
}

/// A published configuration epoch at `revision` with `values`.
fn epoch(revision: i64, values: Value) -> ConfigEpoch {
    let values: Map<String, Value> = match values {
        Value::Object(values) => values,
        _ => Map::new(),
    };
    ConfigEpoch {
        revision,
        active_values: Arc::new(values),
    }
}

/// An internal caller with no backend behind it.
struct NoBackend;

impl InternalCall for NoBackend {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        _outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async { Err(InternalCallError::Unavailable) })
    }
}

/// Whether `done` holds within five seconds of (paused or real) runtime time.
async fn within_five_seconds(done: impl Fn() -> bool) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

/// Each start reads the node name exactly once, on a thread other than the runtime's, for
/// a native mount with `/mcp` exposed, and never when exposure is off or the mount does not
/// serve natively.
#[tokio::test]
async fn the_node_name_is_read_once_on_a_blocking_thread_only_for_an_exposed_native_mount() {
    let runtime_thread = std::thread::current().id();
    let rows = [
        (
            "native, tailnet",
            GatewayMount::Native,
            json!({"mcp_exposure.mode": "tailnet"}),
        ),
        (
            "native, funnel on 8443",
            GatewayMount::Native,
            json!({"mcp_exposure.mode": "funnel", "mcp_exposure.port": 8443}),
        ),
        (
            "native, exposure off",
            GatewayMount::Native,
            json!({"mcp_exposure.mode": "off"}),
        ),
        (
            "native, no exposure configured",
            GatewayMount::Native,
            json!({}),
        ),
        (
            "proxy, tailnet",
            GatewayMount::Proxy,
            json!({"mcp_exposure.mode": "tailnet"}),
        ),
    ];
    let mut observed = Vec::new();
    for (label, mount, values) in rows {
        let (_status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
        let handles = ContextHandles::new(Some(receiver), epoch(1, values));
        let reads = Arc::new(Mutex::new(Vec::new()));
        let context = handles.context(ContextExtensions::new());
        let _runtime = start(&context, BIND, mount, counted_node_name(&reads)).await;
        let reads = reads.lock().expect("node-name reads").clone();
        let off_runtime_thread = reads.iter().all(|thread| *thread != runtime_thread);
        observed.push((label, reads.len(), off_runtime_thread));
    }
    assert_eq!(
        observed,
        vec![
            ("native, tailnet", 1, true),
            ("native, funnel on 8443", 1, true),
            ("native, exposure off", 0, true),
            ("native, no exposure configured", 0, true),
            ("proxy, tailnet", 0, true),
        ]
    );
}

/// The running host policy is the one built from the epoch current at start, with the
/// node name read then; an epoch published later leaves it as it was.
#[tokio::test]
async fn a_config_epoch_published_after_start_leaves_the_running_host_policy() {
    let (_status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
    let handles = ContextHandles::new(
        Some(receiver),
        epoch(
            1,
            json!({"mcp_allowed_hosts": [LISTED], "mcp_exposure.mode": "tailnet"}),
        ),
    );
    let reads = Arc::new(Mutex::new(Vec::new()));
    let context = handles
        .install(
            ContextExtensions::new(),
            GatewayMount::Native,
            counted_node_name(&reads),
        )
        .await;
    let allowance = |context: &FamilyContext| {
        context.extension::<NativeRuntime>().and_then(|runtime| {
            runtime.host_policy().map(|policy| {
                (
                    policy.allowed_hosts().to_vec(),
                    policy.allowed_origins().to_vec(),
                )
            })
        })
    };
    let before = allowance(&context);
    let published = handles
        .config_publisher
        .reload(|| async {
            Ok::<_, Infallible>(epoch(
                2,
                json!({"mcp_allowed_hosts": ["other.example.test"], "mcp_exposure.mode": "off"}),
            ))
        })
        .await;
    let after = allowance(&context);
    let started_with = Some((
        vec![
            "127.0.0.1:*".to_owned(),
            "localhost:*".to_owned(),
            "[::1]:*".to_owned(),
            LISTED.to_owned(),
            NODE.to_owned(),
        ],
        vec![
            "http://127.0.0.1:*".to_owned(),
            "http://localhost:*".to_owned(),
            "http://[::1]:*".to_owned(),
            format!("https://{LISTED}"),
            format!("https://{NODE}"),
        ],
    ));
    assert_eq!(
        (
            before,
            published,
            context.config_epoch().revision,
            after,
            reads.lock().expect("node-name reads").len(),
        ),
        (started_with.clone(), Ok(true), 2, started_with, 1)
    );
}

/// While the runtime lives its cleanup task drops entries on a backend publish, with no
/// cleanup task started by the test; once the runtime is dropped the task is gone and
/// holds the session table no longer.
#[tokio::test(start_paused = true)]
async fn the_session_cleanup_runs_while_the_runtime_lives_and_stops_when_it_drops() {
    let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
    let handles = ContextHandles::new(Some(receiver), ConfigEpoch::unpublished());
    let mut extensions = ContextExtensions::new();
    extensions.insert(Arc::new(NoBackend) as Arc<dyn InternalCall>);
    let runtime = start(
        &handles.context(extensions),
        BIND,
        GatewayMount::Native,
        no_node_name(),
    )
    .await;
    let table = runtime.sessions().cloned();
    let owner = OwnerKey::ApiKey {
        user_id: "user-1".into(),
        machine_id: "machine-1".into(),
        key_id: "key-1".into(),
    };
    let opened = table.as_ref().is_some_and(|table| {
        let snapshot = table.snapshot();
        table.admit("runtime-session", owner, &snapshot).is_some()
    });
    let published = status.send(BackendStatus::Stopped).is_ok();
    let drained =
        within_five_seconds(|| table.as_ref().is_some_and(|table| table.is_empty())).await;
    // Keep the table alive and observe the cleanup future dropping its own watch receiver.
    let receivers_while_running = status.receiver_count();
    drop(runtime);
    let stopped =
        within_five_seconds(|| status.receiver_count() + 1 == receivers_while_running).await;
    let released = table.as_ref().map(Arc::downgrade);
    drop(table);
    let allocation_released = within_five_seconds(|| {
        released
            .as_ref()
            .is_some_and(|table| table.upgrade().is_none())
    })
    .await;
    assert_eq!(
        (opened, published, drained, stopped, allocation_released),
        (true, true, true, true, true)
    );
}
