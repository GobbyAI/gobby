use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, request::Parts};
use axum::{Json, Router, response::IntoResponse, routing::post};
use gobby_core::admission::AgentClaims;
use gobby_daemon::closure_evaluator::{CLOSURE_POLICY_OP, WorkerClosureEvaluator};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::lifecycle::worker_exchange::{ExchangeDriver, StopFlag};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::lifecycle::worker_ops::{WorkerOpClient, WorkerOps};
use gobby_daemon::mcp::compat_client::{CALL_REPLY_MAX_BYTES, CompatClient, LARGE_REPLY_PERMITS};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::proxy_backend::ProxyBackend;
use gobby_daemon::mcp::rest::CALL_PATH;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::surface::GatewayMount;
use gobby_test_support::credentials::{mint_session_token, write_capability_signing_key};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use super::*;
use crate::mcp_runtime::{ContextHandles, no_node_name};

struct FixtureSession;

impl AgentAuthority for FixtureSession {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            Ok(claims.session_id == CALLER
                && claims.project_id == PROJECT
                && claims.machine_id == MACHINE)
        })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            Ok((reference == CALLER && project == PROJECT).then(|| CALLER.to_owned()))
        })
    }
}

impl CallerSessions for FixtureSession {
    fn resolve<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async { None })
    }
}

struct AllowFixtureDispatch;

impl PreDispatch for AllowFixtureDispatch {
    fn deadline(&self) -> Duration {
        OBSERVED_WITHIN
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

#[derive(Default)]
struct WorkerLog {
    requests: Mutex<Vec<Value>>,
    unavailable: AtomicBool,
}

struct PolicyPeer(Arc<WorkerLog>);

impl WorkerChannel for PolicyPeer {
    async fn exchange(&mut self, bytes: &[u8], _: usize) -> Result<Vec<u8>, ChannelError> {
        let request: Value = serde_json::from_slice(bytes).map_err(|_| ChannelError)?;
        self.0.requests.lock().unwrap().push(request.clone());
        let decision = if self.0.unavailable.load(Ordering::Relaxed) {
            Value::Null
        } else {
            json!({
                "_type": "ClosureDecision",
                "allowed": true,
                "blockers": [],
                "policy_revision": "fixture-policy",
                "snapshot_revision": "fixture-snapshot",
            })
        };
        Ok(json!({
            "protocol_version": 1,
            "generation": request["generation"],
            "operation_id": request["operation_id"],
            "result": decision,
        })
        .to_string()
        .into_bytes())
    }
}

struct Gateway {
    door: FrontDoor,
    bearer: String,
    worker: Arc<WorkerLog>,
    publisher: Arc<RecordingPublisher>,
    _home: tempfile::TempDir,
    _driver: ExchangeDriver,
    _retired: mpsc::UnboundedReceiver<gobby_daemon::lifecycle::worker_exchange::Retire>,
    context_stub: tokio::task::JoinHandle<()>,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.context_stub.abort();
    }
}

impl Gateway {
    async fn open(hub: &Hub) -> Result<Self> {
        let worker = Arc::new(WorkerLog::default());
        let (retire, retired) = mpsc::unbounded_channel();
        let (driver, client) = ExchangeDriver::spawn(
            PolicyPeer(Arc::clone(&worker)),
            WorkerSession::new(1).expect("a nonzero worker generation"),
            retire.clone(),
        );
        let ops = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
        let evaluator = WorkerClosureEvaluator(WorkerOps::new(watch::channel(Some(ops)).1));
        let publisher = Arc::new(RecordingPublisher::default());
        let mut fragments = task_close_candidate::fragments(
            Arc::clone(&hub.pool),
            Uuid::parse_str(MACHINE)?,
            Arc::new(evaluator),
            Some(publisher.clone()),
        );
        fragments.extend(read_fragments(Arc::clone(&hub.pool)));
        let registry = ToolRegistry::new(compose(fragments))?;
        let entries = registry
            .tools(TASKS)
            .map(|tool| (ToolKey::new(TASKS, tool.name()), Backend::Native));
        let policy: Arc<dyn PreDispatch> = Arc::new(AllowFixtureDispatch);
        let table = BackendTable::new(entries, Some(Arc::clone(&policy)))?;
        let home = tempfile::tempdir()?;
        let key = [23; 32];
        write_capability_signing_key(home.path(), &key)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        let bearer = mint_session_token(&key, CALLER, PROJECT, MACHINE, now, 120);
        let auth = Arc::new(AuthState::new(
            "task-candidates-fixture".into(),
            None,
            PathBuf::new(),
        )?);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = listener.local_addr()?;
        let stub = Router::new()
            .route(
                "/api/internal/mcp-compat/tools/context",
                post(|| async {
                    Json(json!({
                        "compat": 1,
                        "session_id": CALLER,
                        "project_id": PROJECT,
                        "dispatch_project_id": PROJECT,
                    }))
                }),
            )
            .fallback(|| async {
                (
                    StatusCode::IM_A_TEAPOT,
                    Json(json!({"error": "unexpected backend dispatch"})),
                )
                    .into_response()
            });
        let context_stub = tokio::spawn(async move {
            axum::serve(listener, stub)
                .await
                .expect("fixture context endpoint");
        });
        let internal = InternalCaller::new(FrontDoorState::new(
            target,
            BackendState::Down,
            auth.clone(),
        ));
        let compat = CompatClient::new(internal, CALL_REPLY_MAX_BYTES, LARGE_REPLY_PERMITS);
        let mut extensions = Extensions::new();
        extensions.insert(
            NativeTools::new(registry, table, Arc::new(FixtureSession))
                .with_machine(Some(MACHINE.to_owned()))
                .with_proxy(Arc::new(ProxyBackend::new(policy, compat))),
        );
        let mut handles = ContextHandles::new(None, ConfigEpoch::unpublished());
        handles.serve_pool = Some(Arc::clone(&hub.pool));
        let context = handles
            .install(extensions, GatewayMount::Native, no_node_name())
            .await;
        let state = FrontDoorState {
            context: Arc::new(context),
            ..FrontDoorState::new(target, BackendState::Down, auth)
        }
        .with_credential_home(home.path().to_owned())
        .with_agent_authority(Arc::new(FixtureSession));
        let families = GatewayMount::Native.families(FAMILIES);
        let routes = RouteTable::new(&families, &Default::default(), &state);
        Ok(Self {
            door: FrontDoor::new(state, routes),
            bearer,
            worker,
            publisher,
            _home: home,
            _driver: driver,
            _retired: retired,
            context_stub,
        })
    }

    async fn send(&self, tool: &str, arguments: Value, verified: bool) -> Result<(u16, Value)> {
        let mut request = Request::post(CALL_PATH)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("X-Gobby-Session-Id", CALLER)
            .header("X-Gobby-Project-Id", PROJECT);
        if verified {
            request = request.header("authorization", format!("Bearer {}", self.bearer));
        }
        let body = json!({"server_name": TASKS, "tool_name": tool, "arguments": arguments});
        let peer = SocketAddr::from(([127, 0, 0, 1], 44000));
        let response = self
            .door
            .handle(request.body(Body::from(body.to_string()))?, peer, false)
            .await;
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn tool(&self, tool: &str, arguments: Value) -> Result<Value> {
        let (status, reply) = self.send(tool, arguments, true).await?;
        ensure!(status == 200, "{tool}: {status} {reply}");
        Ok(reply.get("result").cloned().unwrap_or(reply))
    }
}

async fn checkout(hub: &Hub) -> Result<tempfile::TempDir> {
    let checkout = tempfile::tempdir()?;
    let root = checkout.path().canonicalize()?;
    git(&root, &["init", "--initial-branch=main"])?;
    git(&root, &["config", "core.abbrev", "12"])?;
    std::fs::create_dir(root.join(".gobby"))?;
    std::fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    git(&root, &["add", "."])?;
    git(&root, &["commit", "-m", "Fixture base"])?;
    hub.pool
        .get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[
                &MACHINE,
                &PROJECT,
                &root.to_str().context("fixture checkout")?,
            ],
        )
        .await?;
    Ok(checkout)
}

/// Bind [`CALLER`] to the fixture definition with `terms` added.
async fn bind_caller(hub: &Hub, terms: Value) -> Result<()> {
    let db = hub.pool.get().await?;
    db.execute(
        "UPDATE session_variables SET variables = variables || $1
         WHERE session_id = $2::text::uuid",
        &[&json!({"_agent_type": "candidate-claims-fixture"}), &CALLER],
    )
    .await?;
    db.execute(
        "UPDATE agent_definitions SET definition_json = definition_json || $1
         WHERE project_id = $2::text::uuid",
        &[&terms, &PROJECT],
    )
    .await?;
    Ok(())
}

/// Commit `file` for task `#2` on the current branch and return the commit.
fn commit(root: &Path, file: &str) -> Result<String> {
    std::fs::write(root.join(file), "fixture change\n")?;
    git(root, &["add", file])?;
    let subject = format!("[task-candidates-#2] Add {file}");
    git(root, &["commit", "-m", &subject])?;
    let sha = std::fs::read_to_string(root.join(".git/refs/heads/fixture-change"))?;
    Ok(sha.trim().to_owned())
}

/// Put the checkout on the branch `tool` needs. The branch of the main checkout is the
/// integration branch, whose commits cannot be unlinked; the auto-link scan reads that branch.
fn stand_for(root: &Path, tool: &str) -> Result<()> {
    let branch = if tool == "auto_link_commits" {
        "fixture-change"
    } else {
        "main"
    };
    git(root, &["checkout", branch])
}

#[tokio::test]
async fn verified_close_gateway_refuses_unsafe_inputs_then_closes_once() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let hub = Hub::open().await?;
    let checkout = checkout(&hub).await?;
    // Only a definition that respects task protections has the protection policy read.
    bind_caller(&hub, json!({"respect_task_protections": true})).await?;
    let gateway = Gateway::open(&hub).await?;
    let request = json!({"task_id": "#2"});
    let (status, reply) = gateway.send("close_task", request.clone(), false).await?;
    assert!(matches!(status, 401 | 403), "{status} {reply}");

    let recovery = checkout.path().join(".gobby/.project-update-recovery");
    std::fs::create_dir(&recovery)?;
    std::fs::set_permissions(&recovery, std::fs::Permissions::from_mode(0o700))?;
    std::fs::write(recovery.join("pending.json"), "{}")?;
    let refused = gateway.tool("close_task", request.clone()).await?;
    assert_eq!(
        refused["error"], "task_protection_policy_unavailable",
        "{refused}"
    );
    assert!(gateway.worker.requests.lock().unwrap().is_empty());
    std::fs::remove_dir_all(recovery)?;

    gateway.worker.unavailable.store(true, Ordering::Relaxed);
    let unavailable = gateway.tool("close_task", request.clone()).await?;
    assert_eq!(
        unavailable["error"], "closure_snapshot_unavailable",
        "{unavailable}"
    );
    let db = hub.pool.get().await?;
    let open: bool = db
        .query_one(
            "SELECT closed_at IS NULL FROM tasks WHERE id = $1::text::uuid",
            &[&ESCALATED],
        )
        .await?
        .get(0);
    assert!(open);
    assert!(gateway.publisher.filters().is_empty());
    drop(db);

    gateway.worker.unavailable.store(false, Ordering::Relaxed);
    let closed = gateway.tool("close_task", request.clone()).await?;
    assert_eq!(closed["closed"], true, "{closed}");
    let repeated = gateway.tool("close_task", request).await?;
    assert_eq!(repeated["closed"], true, "{repeated}");
    {
        let requests = gateway.worker.requests.lock().unwrap();
        assert!(requests.len() >= 2);
        for frame in requests.iter() {
            assert_eq!(frame["body"]["op"], CLOSURE_POLICY_OP, "{frame}");
            assert_eq!(
                frame["body"]["params"]["snapshot"]["task"]["id"], ESCALATED,
                "{frame}"
            );
        }
    }
    let db = hub.pool.get().await?;
    let linked: i64 = db
        .query_one(
            "SELECT count(*) FROM session_tasks
         WHERE session_id = $1::text::uuid AND task_id = $2::text::uuid AND action = 'closed'",
            &[&CALLER, &ESCALATED],
        )
        .await?
        .get(0);
    assert_eq!(linked, 1);
    let published = gateway.publisher.filters();
    let progress: Vec<_> = published
        .iter()
        .filter(|frame| frame["event"] == "task_progress")
        .collect();
    assert_eq!(progress.len(), 1);
    assert_eq!(progress[0]["task_id"], ESCALATED);
    assert_eq!(progress[0]["state"], "closed");
    assert_eq!(progress[0]["parent_session_id"], PARENT);
    Ok(())
}

#[tokio::test]
async fn verified_close_gateway_dispatches_evidence_and_commit_links() -> Result<()> {
    let hub = Hub::open().await?;
    let checkout = checkout(&hub).await?;
    let root = checkout.path().canonicalize()?;
    git(&root, &["checkout", "-b", "fixture-change"])?;
    let sha = commit(&root, "change.txt")?;
    bind_caller(&hub, json!({"task_attestation_writes": ["*"]})).await?;

    let gateway = Gateway::open(&hub).await?;
    let submission = json!({
        "task_id": "#2",
        "kind": "fixture-evidence",
        "result": "verified",
        "summary": "Fixture evidence",
        "idempotency_key": "fixture-evidence-key",
    });
    let first = gateway
        .tool("record_attestation", submission.clone())
        .await?;
    assert_eq!(first["created"], true, "{first}");
    let replay = gateway.tool("record_attestation", submission).await?;
    assert_eq!(replay["created"], false, "{replay}");
    assert_eq!(first["record"], replay["record"]);
    let listed = gateway
        .tool("list_attestations", json!({"task_id": "#2"}))
        .await?;
    assert_eq!(listed["attestations"], json!([first["record"]]), "{listed}");

    let link = json!({"task_id": "#2", "commit_sha": sha});
    let linked = gateway.tool("link_commit", link.clone()).await?;
    assert_eq!(linked["commits"], json!([&sha[..12]]), "{linked}");
    let repeated = gateway.tool("link_commit", link.clone()).await?;
    assert_eq!(repeated["commits"], linked["commits"], "{repeated}");
    let diff = gateway
        .tool("get_task_diff", json!({"task_id": "#2"}))
        .await?;
    assert!(diff.to_string().contains("change.txt"), "{diff}");
    let mut unlink = link;
    unlink["reason"] = json!("Fixture unlink");
    stand_for(&root, "unlink_commit")?;
    let unlinked = gateway.tool("unlink_commit", unlink).await?;
    assert_eq!(unlinked["commits"], json!([]), "{unlinked}");
    stand_for(&root, "auto_link_commits")?;
    let scanned = gateway
        .tool("auto_link_commits", json!({"task_id": "#2"}))
        .await?;
    assert_eq!(scanned["total_linked"], 1, "{scanned}");
    let db = hub.pool.get().await?;
    let commits: Value = db
        .query_one(
            "SELECT commits FROM tasks WHERE id = $1::text::uuid",
            &[&ESCALATED],
        )
        .await?
        .get(0);
    assert_eq!(commits, linked["commits"]);

    let repair = gateway
        .tool(
            "repair_closed_candidate",
            json!({
                "task_id": "#2", "review_id": Uuid::nil(), "expected_closed_commit_sha": sha,
                "reason": "Repair without an archived review",
            }),
        )
        .await?;
    assert_eq!(
        repair["error"], "closed_candidate_repair_refused",
        "{repair}"
    );
    Ok(())
}

/// Everything the close, attestation and commit-link writes change for [`ESCALATED`].
async fn written(hub: &Hub) -> Result<Value> {
    Ok(hub
        .pool
        .get()
        .await?
        .query_one(
            "SELECT jsonb_build_object(
                'task', to_jsonb(t),
                'sessions', (SELECT count(*) FROM session_tasks WHERE task_id = t.id),
                'events', (SELECT count(*) FROM task_lifecycle_events WHERE task_id = t.id),
                'variables', (SELECT variables FROM session_variables
                              WHERE session_id = $2::text::uuid))
             FROM tasks t WHERE id = $1::text::uuid",
            &[&ESCALATED, &CALLER],
        )
        .await?
        .get(0))
}

#[tokio::test]
async fn verified_close_gateway_writes_nothing_under_a_lost_lease() -> Result<()> {
    let hub = Hub::open().await?;
    let checkout = checkout(&hub).await?;
    let root = checkout.path().canonicalize()?;
    git(&root, &["checkout", "-b", "fixture-change"])?;
    let linked = commit(&root, "linked.txt")?;
    let unlinked = commit(&root, "unlinked.txt")?;
    commit(&root, "scanned.txt")?;
    bind_caller(&hub, json!({"task_attestation_writes": ["*"]})).await?;
    let gateway = Gateway::open(&hub).await?;
    gateway
        .tool(
            "link_commit",
            json!({"task_id": "#2", "commit_sha": linked}),
        )
        .await?;

    let writes = [
        (
            "record_attestation",
            json!({"task_id": "#2", "kind": "fixture-evidence", "result": "verified",
                   "summary": "Fixture evidence", "idempotency_key": "lost-lease-key"}),
        ),
        (
            "unlink_commit",
            json!({"task_id": "#2", "commit_sha": linked, "reason": "Fixture unlink"}),
        ),
        (
            "link_commit",
            json!({"task_id": "#2", "commit_sha": unlinked}),
        ),
        ("auto_link_commits", json!({"task_id": "#2"})),
        ("close_task", json!({"task_id": "#2"})),
    ];
    let before = written(&hub).await?;
    let set_epoch = "UPDATE deployment_runtime SET fencing_epoch = $1 WHERE deployment_token = $2";
    for lease in ["superseded", "revoked"] {
        if lease == "superseded" {
            let db = hub.pool.get().await?;
            db.execute(set_epoch, &[&2_i64, &FENCE]).await?;
        } else {
            hub.pool.rebind_fence(WriteFence::new(FENCE, 2));
            hub.pool.revoke_fence();
        }
        for (tool, arguments) in &writes {
            stand_for(&root, tool)?;
            let (status, reply) = gateway.send(tool, arguments.clone(), true).await?;
            assert!(
                status != 200 || reply["success"] == false || reply["result"]["error"].is_string(),
                "{lease} {tool}: {status} {reply}"
            );
            assert_eq!(written(&hub).await?, before, "{lease} {tool}");
        }
        assert!(gateway.publisher.filters().is_empty(), "{lease}");
    }

    // The same calls write under a live lease, so only the lease refused them.
    hub.pool.rebind_fence(WriteFence::new(FENCE, 2));
    let mut last = before;
    for (tool, arguments) in writes {
        stand_for(&root, tool)?;
        let reply = gateway.tool(tool, arguments).await?;
        let now = written(&hub).await?;
        assert_ne!(now, last, "{tool}: {reply}");
        last = now;
    }
    assert!(!last["task"]["closed_at"].is_null(), "{last}");
    Ok(())
}
