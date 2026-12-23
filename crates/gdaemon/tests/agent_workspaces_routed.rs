use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt as _;
use gobby_agents::activation::ActivationError;
use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding,
};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_daemon::agent_workspaces::AgentWorkspaceBinding;
use gobby_daemon::agent_workspaces::routed::{
    FenceClock, RoutedWorkspaceBinding, WorkspaceRouteState, bind_through_node,
};
use gobby_daemon::node_commands::workspace_bind::{WorkspaceBindCommand, WorkspaceBindResult};
use gobby_daemon::node_commands::{
    CommandFrame, ErrReply, ErrorBody, FalseFlag, OkReply, ReplyFrame, ReplyResult, ReplyTag,
    TrueFlag,
};
use gobby_daemon::nodes::HubNodes;
use gobby_daemon::nodes::agents::{
    NodeAgents, commands::dispatch, launch::LaunchContext, sandbox::runtime::SrtInstallation,
};
use gobby_daemon::nodes::registry::{CommandReceiver, Registry};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};
use uuid::Uuid;

use crate::agent_workspaces::{
    DEFINITION, Fixture, NAME, OTHER_SESSION, PROJECT, SESSION, fixture, named_request,
};

const HUB: Uuid = Uuid::from_u128(0xa4000000_0000_4000_8000_000000000001);
const NODE: Uuid = Uuid::from_u128(0xa4000000_0000_4000_8000_000000000002);
const WAIT: Duration = Duration::from_secs(3);
const REPLY_PATH_MARKER: &str = "synthetic-private-reply-path";
const REPLY_TEXT: &str = "synthetic private reply text";

#[derive(Default)]
struct Attempts {
    started: Cell<usize>,
    completed: Notify,
}

impl Attempts {
    fn get(&self) -> usize {
        self.started.get()
    }
}

struct Router {
    hub: AgentWorkspaceBinding,
    state: WorkspaceRouteState,
    nodes: HubNodes,
}

impl Router {
    fn new(fixture: &Fixture) -> Self {
        Self {
            hub: AgentWorkspaceBinding::new(fixture.root()),
            state: WorkspaceRouteState::default(),
            nodes: HubNodes {
                db: fixture.pool.clone(),
                registry: Registry::default(),
                timing: Default::default(),
            },
        }
    }

    fn connect(&self) -> CommandReceiver {
        let (connection, _shutdown, receiver) = self.nodes.registry.register(NODE);
        assert!(self.nodes.registry.mark_live(NODE, connection));
        receiver
    }

    async fn bind(
        &self,
        request: &DefinitionBindingRequest,
        attempts: &Attempts,
        deadline: Instant,
    ) -> Result<String, ActivationError> {
        let binding = RoutedWorkspaceBinding::new(HUB, &self.hub, &self.state);
        bind_through_node(&binding, Some(&self.nodes), deadline, async |binding| {
            attempts.started.set(attempts.get() + 1);
            let result = attempt(&self.nodes.db, binding, request).await;
            attempts.completed.notify_one();
            result
        })
        .await
    }
}

fn request(
    machine: Uuid,
    session: &str,
    seq_num: i32,
    persistent: bool,
) -> DefinitionBindingRequest {
    DefinitionBindingRequest {
        machine_id: machine.to_string(),
        session_id: session.into(),
        seq_num,
        persistent,
        ..named_request()
    }
}

async fn seed_node_session(pool: &Pool, session: &str) {
    let conn = pool.get().await.expect("node fixture connection");
    conn.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         SELECT $1, 'node-workspace-fixture', owner_user_id FROM machines WHERE id = $2
         ON CONFLICT (id) DO NOTHING",
        &[&NODE, &HUB],
    )
    .await
    .expect("insert fixture node");
    conn.execute(
        "UPDATE sessions SET machine_id = $1 WHERE id = $2::text::uuid",
        &[&NODE, &session],
    )
    .await
    .expect("place fixture session on node");
}

async fn attempt(
    pool: &Pool,
    binding: &impl DefinitionWorkspaceBinding,
    request: &DefinitionBindingRequest,
) -> Result<String, ActivationError> {
    pool.transaction(None, async |tx| {
        tx.query_one(
            "SELECT id FROM sessions WHERE id = $1::text::uuid FOR UPDATE",
            &[&request.session_id],
        )
        .await?;
        // A write before binding makes rollback observable.
        let before = json!({"attempt_in_progress": true});
        tx.execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&request.session_id, &before],
        )
        .await?;
        let bound = binding
            .rebind(tx, request)
            .await
            .map_err(ActivationError::Workspace)?;
        let variables = json!({"_agent_type": DEFINITION, "_agent_workspace_dir": bound.dir});
        tx.execute(
            "UPDATE session_variables SET variables = $2 WHERE session_id = $1::text::uuid",
            &[&request.session_id, &variables],
        )
        .await?;
        Ok(bound.dir)
    })
    .await
}

async fn stored(pool: &Pool, session: &str) -> Option<Value> {
    pool.get()
        .await
        .expect("workspace fixture connection")
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session],
        )
        .await
        .expect("read stored workspace variables")
        .map(|row| row.get(0))
}

async fn seed_owner(pool: &Pool, session: &str) {
    let variables = json!({
        "_agent_type": DEFINITION,
        "_agent_workspace_dir": format!("/existing/agents_workspaces/{NAME}/{DEFINITION}/current"),
    });
    pool.get()
        .await
        .expect("owner fixture connection")
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, $2)",
            &[&session, &variables],
        )
        .await
        .expect("seed live workspace owner");
}

async fn expire(pool: &Pool, session: &str) {
    pool.get()
        .await
        .expect("owner fixture connection")
        .execute(
            "UPDATE sessions SET status = 'expired' WHERE id = $1::text::uuid",
            &[&session],
        )
        .await
        .expect("expire workspace owner");
}

async fn frame(receiver: &mut CommandReceiver) -> Option<WorkspaceBindCommand> {
    match timeout(WAIT, receiver.recv()).await {
        Ok(Some(CommandFrame::WorkspaceBind(command))) => Some(command),
        Ok(None) | Err(_) => None,
        Ok(Some(other)) => panic!("unexpected node command: {other:?}"),
    }
}

fn reply_path(receiver: &CommandReceiver, command: &WorkspaceBindCommand, path: &str) {
    receiver.resolve(ReplyFrame::Ok(OkReply {
        frame_type: ReplyTag,
        v: command.v,
        request_id: command.request_id.to_string(),
        ok: TrueFlag,
        result: ReplyResult::WorkspaceBind(WorkspaceBindResult { path: path.into() }),
    }));
}

fn reply_error(receiver: &CommandReceiver, command: &WorkspaceBindCommand, code: &str) {
    receiver.resolve(ReplyFrame::Err(ErrReply {
        frame_type: ReplyTag,
        v: command.v,
        request_id: command.request_id.to_string(),
        ok: FalseFlag,
        error: ErrorBody {
            code: code.into(),
            message: REPLY_TEXT.into(),
            stage: None,
        },
    }));
}

fn refused(result: Result<String, ActivationError>, code: &str) {
    let error = result.expect_err("node binding must refuse");
    let display = error.to_string();
    let debug = format!("{error:?}");
    for sentinel in [REPLY_PATH_MARKER, REPLY_TEXT] {
        assert!(
            !display.contains(sentinel),
            "display exposed node reply data"
        );
        assert!(!debug.contains(sentinel), "debug exposed node reply data");
    }
    assert_eq!(display, "Agent workspace is unavailable");
    let ActivationError::Workspace(workspace) = error else {
        panic!("expected workspace refusal, got {error:?}");
    };
    assert_eq!(workspace.reason, code);
}

async fn scripted(
    router: &Router,
    receiver: &mut CommandReceiver,
    request: &DefinitionBindingRequest,
    answer: impl FnOnce(&CommandReceiver, &WorkspaceBindCommand),
) -> Result<String, ActivationError> {
    let attempts = Attempts::default();
    let bind = router.bind(request, &attempts, Instant::now() + WAIT);
    tokio::pin!(bind);
    let command = tokio::select! {
        _ = &mut bind => None,
        command = frame(receiver) => command,
    }
    .expect("eligible node request must reach the scripted node");
    answer(receiver, &command);
    bind.await
}

#[test]
fn a_hub_request_binds_on_the_hub() {
    fixture(async |fixture| {
        let router = Router::new(&fixture);
        let request = request(HUB, SESSION, 7, false);
        let direct = fixture
            .bind(&fixture.root(), &request)
            .await
            .expect("hub baseline");
        let attempts = Attempts::default();
        let routed = router
            .bind(&request, &attempts, Instant::now() + WAIT)
            .await
            .expect("hub route must bind");
        assert_eq!(routed, direct);
        assert_eq!(attempts.get(), 1);
        assert!(Path::new(&routed).is_dir());
    });
}

#[test]
fn a_node_request_binds_through_one_node_call() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, SESSION).await;
        let router = Router::new(&fixture);
        let mut receiver = router.connect();
        let request = request(NODE, SESSION, 7, false);
        let attempts = Attempts::default();
        let bind = router.bind(&request, &attempts, Instant::now() + WAIT);
        tokio::pin!(bind);
        let command = tokio::select! {
            _ = &mut bind => None,
            command = frame(&mut receiver) => command,
        }
        .expect("first attempt must dispatch workspace.bind");
        assert_eq!(attempts.get(), 1);
        assert_eq!(stored(&fixture.pool, SESSION).await, None);
        assert_eq!(command.payload.project_id.to_string(), PROJECT);
        assert_eq!(command.payload.project_name, NAME);
        assert_eq!(command.payload.definition, DEFINITION);
        assert_eq!(command.payload.session_id.to_string(), SESSION);
        assert_eq!(command.payload.session_seq, 7);
        assert!(!command.payload.persistent);
        assert_eq!(command.payload.fence, None);
        let path = format!("/node/agents_workspaces/{NAME}/{DEFINITION}/session-7");
        reply_path(&receiver, &command, &path);
        assert_eq!(bind.await.expect("bound node path"), path);
        assert_eq!(attempts.get(), 2);
        assert!(
            receiver.recv().now_or_never().is_none(),
            "one activation must send exactly one node command"
        );
        assert_eq!(
            stored(&fixture.pool, SESSION).await.unwrap()["_agent_workspace_dir"],
            path
        );
        assert!(!fixture.root().exists());
    });
}

#[test]
fn no_session_lock_is_held_while_the_node_answers() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, SESSION).await;
        fixture.pool.get().await.unwrap().execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, '{}')",
            &[&SESSION],
        ).await.expect("seed variables row");
        let router = Router::new(&fixture);
        let mut receiver = router.connect();
        let request = request(NODE, SESSION, 7, false);
        let attempts = Attempts::default();
        let bind = router.bind(&request, &attempts, Instant::now() + WAIT);
        tokio::pin!(bind);
        let command = tokio::select! {
            _ = &mut bind => None,
            command = frame(&mut receiver) => command,
        }
        .expect("node must receive a bind before the lock probe");
        fixture.pool.transaction(None, async |tx| {
            tx.query_one("SELECT id FROM sessions WHERE id = $1::text::uuid FOR UPDATE NOWAIT", &[&SESSION]).await?;
            tx.query_one("SELECT session_id FROM session_variables WHERE session_id = $1::text::uuid FOR UPDATE NOWAIT", &[&SESSION]).await?;
            Ok::<_, TransactionError>(())
        }).await.expect("both rows must be unlocked during node I/O");
        let path = format!("/node/agents_workspaces/{NAME}/{DEFINITION}/session-7");
        reply_path(&receiver, &command, &path);
        assert_eq!(bind.await.expect("bound node path"), path);
    });
}

#[test]
fn a_failed_node_call_commits_nothing() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, SESSION).await;
        let router = Router::new(&fixture);
        let request = request(NODE, SESSION, 7, false);
        let attempts = Attempts::default();
        let deadline = Instant::now() + WAIT;
        refused(
            router.bind(&request, &attempts, deadline).await,
            "node_offline",
        );
        assert!(Instant::now() < deadline);
        assert_eq!(stored(&fixture.pool, SESSION).await, None);

        let mut receiver = router.connect();
        let timeout_deadline = Instant::now() + Duration::from_millis(500);
        let bind = router.bind(&request, &attempts, timeout_deadline);
        tokio::pin!(bind);
        let unanswered = tokio::select! {
            _ = &mut bind => None,
            command = frame(&mut receiver) => command,
        };
        assert!(
            unanswered.is_some(),
            "the node must receive the unanswered request"
        );
        let result = timeout(WAIT, &mut bind)
            .await
            .expect("bounded node refusal");
        refused(result, "node_timeout");
        assert_eq!(stored(&fixture.pool, SESSION).await, None);

        for code in ["unknown_command", "unsupported_version"] {
            let result = scripted(&router, &mut receiver, &request, |receiver, command| {
                reply_error(receiver, command, code);
            })
            .await;
            refused(result, code);
            assert_eq!(stored(&fixture.pool, SESSION).await, None);
        }

        let suffix = format!("agents_workspaces/{NAME}/{DEFINITION}/session-7");
        let invalid_paths = [
            format!("{REPLY_PATH_MARKER}/{suffix}"),
            format!("/{REPLY_PATH_MARKER}/../{suffix}"),
            format!("/{REPLY_PATH_MARKER}/./{suffix}"),
            format!("/{REPLY_PATH_MARKER}\n/{suffix}"),
            format!("/{REPLY_PATH_MARKER}/{suffix}/wrong"),
            format!("/{REPLY_PATH_MARKER}/{}/{suffix}", "a".repeat(4096)),
        ];
        for path in invalid_paths {
            let result = scripted(&router, &mut receiver, &request, |receiver, command| {
                reply_path(receiver, command, &path);
            })
            .await;
            refused(result, "reply_refused");
            assert_eq!(stored(&fixture.pool, SESSION).await, None);
        }
        assert!(!fixture.root().exists());
    });
}

#[test]
fn an_invalid_machine_id_refuses_without_dispatch_or_writes() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, SESSION).await;
        let router = Router::new(&fixture);
        let mut receiver = router.connect();
        for machine_id in ["", "invalid-machine"] {
            let mut request = request(NODE, SESSION, 7, false);
            request.machine_id = machine_id.to_owned();
            let attempts = Attempts::default();
            let bind = router.bind(&request, &attempts, Instant::now() + WAIT);
            tokio::pin!(bind);
            let result = tokio::select! {
                biased;
                _ = receiver.recv() => panic!("invalid machine must not dispatch"),
                result = &mut bind => result,
            };
            refused(result, "invalid_machine_id");
            assert_eq!(attempts.get(), 1);
            assert_eq!(stored(&fixture.pool, SESSION).await, None);
            assert!(!fixture.root().exists());
        }
    });
}

#[test]
fn routed_reply_paths_accept_windows_and_posix_absolute_paths() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, SESSION).await;
        let router = Router::new(&fixture);
        let mut receiver = router.connect();
        let request = request(NODE, SESSION, 7, false);
        let paths = [
            format!("/node/agents_workspaces/{NAME}/{DEFINITION}/session-7"),
            format!(r"C:\node\agents_workspaces\{NAME}\{DEFINITION}\session-7"),
            format!(r"\\server\share\agents_workspaces\{NAME}\{DEFINITION}\session-7"),
        ];
        for path in paths {
            let result = scripted(&router, &mut receiver, &request, |receiver, command| {
                reply_path(receiver, command, &path);
            })
            .await;
            assert_eq!(result.expect("node absolute path must be accepted"), path);
            assert_eq!(
                stored(&fixture.pool, SESSION).await.unwrap()["_agent_workspace_dir"],
                path
            );
        }
        let before = stored(&fixture.pool, SESSION).await;
        let suffix = format!(r"agents_workspaces\{NAME}\{DEFINITION}\session-7");
        for path in [
            format!(r"C:{REPLY_PATH_MARKER}\{suffix}"),
            format!("{REPLY_PATH_MARKER}/agents_workspaces/{NAME}/{DEFINITION}/session-7"),
            format!(r"C:\{REPLY_PATH_MARKER}\..\{suffix}"),
            format!(r"\\server\share\{REPLY_PATH_MARKER}\.\{suffix}"),
            format!(r"/{REPLY_PATH_MARKER}\../agents_workspaces/{NAME}/{DEFINITION}/session-7"),
            format!(r"\\?\C:\{REPLY_PATH_MARKER}\{suffix}"),
            format!(r"\\.\C:\{REPLY_PATH_MARKER}\{suffix}"),
        ] {
            refused(
                scripted(&router, &mut receiver, &request, |receiver, command| {
                    reply_path(receiver, command, &path);
                })
                .await,
                "reply_refused",
            );
            assert_eq!(stored(&fixture.pool, SESSION).await, before);
        }
        assert!(!fixture.root().exists());
    });
}

#[test]
fn persistent_node_binds_check_liveness_under_the_guard() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, SESSION).await;
        seed_node_session(&fixture.pool, OTHER_SESSION).await;
        let router = Router::new(&fixture);
        let mut receiver = router.connect();
        let first_request = request(NODE, SESSION, 7, true);
        let second_request = request(NODE, OTHER_SESSION, 8, true);
        let first_attempts = Attempts::default();
        let second_attempts = Attempts::default();
        let first = router.bind(&first_request, &first_attempts, Instant::now() + WAIT);
        tokio::pin!(first);
        let command = tokio::select! {
            _ = &mut first => None,
            command = frame(&mut receiver) => command,
        }
        .expect("first persistent request must dispatch");
        assert_eq!(first_attempts.get(), 2);
        assert!(command.payload.fence.is_some_and(|fence| fence > 0));
        let second = router.bind(&second_request, &second_attempts, Instant::now() + WAIT);
        tokio::pin!(second);
        let blocked = tokio::select! {
            biased;
            _ = receiver.recv() => false,
            _ = &mut second => false,
            attempted = timeout(WAIT, second_attempts.completed.notified()) => attempted.is_ok(),
        };
        assert!(
            blocked,
            "second bind must finish preflight and await the guard"
        );
        assert_eq!(second_attempts.get(), 1);
        let path = format!("/node/agents_workspaces/{NAME}/{DEFINITION}/current");
        reply_path(&receiver, &command, &path);
        assert_eq!(first.await.expect("first owner must commit"), path);
        let second_result = tokio::select! {
            result = &mut second => Some(result),
            _ = receiver.recv() => None,
        }
        .expect("second owner must refuse before sending a frame");
        assert!(matches!(second_result, Err(ActivationError::Workspace(_))));
        assert_eq!(second_attempts.get(), 2);
        assert_eq!(stored(&fixture.pool, OTHER_SESSION).await, None);
    });
}

#[test]
fn a_live_owner_on_another_machine_does_not_block_a_node_bind() {
    fixture(async |fixture| {
        seed_owner(&fixture.pool, OTHER_SESSION).await;
        seed_node_session(&fixture.pool, SESSION).await;
        let router = Router::new(&fixture);
        let mut receiver = router.connect();
        let request = request(NODE, SESSION, 7, true);
        let path = format!("/node/agents_workspaces/{NAME}/{DEFINITION}/current");
        let result = scripted(&router, &mut receiver, &request, |receiver, command| {
            reply_path(receiver, command, &path);
        })
        .await;
        assert_eq!(
            result.expect("node owns its own persistent workspace"),
            path
        );
        assert!(stored(&fixture.pool, OTHER_SESSION).await.is_some());
    });
}

#[test]
fn a_live_owner_on_the_same_machine_blocks_a_node_bind() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, SESSION).await;
        seed_node_session(&fixture.pool, OTHER_SESSION).await;
        seed_owner(&fixture.pool, OTHER_SESSION).await;
        let router = Router::new(&fixture);
        let mut receiver = router.connect();
        let request = request(NODE, SESSION, 7, true);
        let attempts = Attempts::default();
        let result = tokio::select! {
            result = router.bind(&request, &attempts, Instant::now() + WAIT) => Some(result),
            _ = receiver.recv() => None,
        }
        .expect("live owner must block dispatch");
        assert!(matches!(result, Err(ActivationError::Workspace(_))));
        assert_eq!(attempts.get(), 1);
        assert_eq!(stored(&fixture.pool, SESSION).await, None);

        expire(&fixture.pool, OTHER_SESSION).await;
        let path = format!("/node/agents_workspaces/{NAME}/{DEFINITION}/current");
        let result = scripted(&router, &mut receiver, &request, |receiver, command| {
            reply_path(receiver, command, &path);
        })
        .await;
        assert_eq!(result.expect("bind after owner expires"), path);
    });
}

fn workspace_listing(root: &Path) -> BTreeSet<PathBuf> {
    let mut paths = BTreeSet::new();
    for entry in fs::read_dir(root).expect("list fixture workspace") {
        let entry = entry.expect("read fixture workspace entry");
        let path = entry.path();
        let kind = entry.file_type().expect("read workspace entry type");
        if kind.is_dir() {
            paths.extend(workspace_listing(&path));
        }
        paths.insert(path);
    }
    paths
}

#[test]
fn hub_persistent_liveness_still_checks_across_machines() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, OTHER_SESSION).await;
        seed_owner(&fixture.pool, OTHER_SESSION).await;
        let router = Router::new(&fixture);
        let request = request(HUB, SESSION, 7, true);
        let direct = fixture.bind(&fixture.root(), &request).await;
        assert!(
            direct.is_err(),
            "legacy hub bind sees the live owner across machines"
        );
        let before = workspace_listing(&fixture.root());
        let attempts = Attempts::default();
        let routed = router
            .bind(&request, &attempts, Instant::now() + WAIT)
            .await;
        assert!(matches!(routed, Err(ActivationError::Workspace(_))));
        assert_eq!(attempts.get(), 1);
        assert_eq!(workspace_listing(&fixture.root()), before);
        let current = fixture.root().join(NAME).join(DEFINITION).join("current");
        assert!(!current.exists());

        expire(&fixture.pool, OTHER_SESSION).await;
        let direct = fixture
            .bind(&fixture.root(), &request)
            .await
            .expect("legacy hub binds after expiry");
        let routed = router
            .bind(&request, &attempts, Instant::now() + WAIT)
            .await;
        assert_eq!(routed.expect("hub route binds after expiry"), direct);
    });
}

#[test]
fn a_late_persistent_frame_does_not_rotate_a_live_current() {
    fixture(async |fixture| {
        seed_node_session(&fixture.pool, SESSION).await;
        seed_node_session(&fixture.pool, OTHER_SESSION).await;
        let router = Router::new(&fixture);
        let mut receiver = router.connect();
        let first_request = request(NODE, SESSION, 7, true);
        let attempts = Attempts::default();
        let deadline = Instant::now() + Duration::from_millis(500);
        let first = router.bind(&first_request, &attempts, deadline);
        tokio::pin!(first);
        let delayed = tokio::select! {
            _ = &mut first => None,
            command = frame(&mut receiver) => command,
        }
        .expect("first persistent frame must be available to delay");
        refused(first.await, "node_timeout");
        assert_eq!(stored(&fixture.pool, SESSION).await, None);

        let temp = tempfile::tempdir().expect("temporary node root");
        let home = temp.path().canonicalize().unwrap().join("node");
        let agents = Arc::new(NodeAgents::open(&home).expect("isolated node agents"));
        let node = Arc::new(LaunchContext {
            installation: SrtInstallation {
                root: Default::default(),
                node: Default::default(),
                runner: Default::default(),
            },
            front_door_url: String::new(),
            home: home.clone(),
            path_env: String::new(),
            ambient: Default::default(),
            cache_env: Default::default(),
            daemon_port: 0,
            websocket_port: 0,
            platform: std::env::consts::OS.into(),
        });
        let second_request = request(NODE, OTHER_SESSION, 8, true);
        let attempts = Attempts::default();
        let second = router.bind(&second_request, &attempts, Instant::now() + WAIT);
        tokio::pin!(second);
        let current = tokio::select! {
            _ = &mut second => None,
            command = frame(&mut receiver) => command,
        }
        .expect("second persistent frame must dispatch after first times out");
        assert!(current.payload.fence.unwrap() > delayed.payload.fence.unwrap());
        let answer = dispatch(agents.clone(), node.clone(), json!(current)).await;
        assert_eq!(answer["ok"], true, "{answer}");
        let path = answer["result"]["path"]
            .as_str()
            .expect("node current path");
        reply_path(&receiver, &current, path);
        assert_eq!(second.await.expect("second owner must commit"), path);
        assert_eq!(
            stored(&fixture.pool, OTHER_SESSION).await.unwrap()["_agent_workspace_dir"],
            path
        );

        let note = Path::new(path).join("note");
        fs::write(&note, "second owner's contents").expect("write second owner's note");
        let owner = home
            .join("agents_workspaces")
            .join(format!("{NAME}.git"))
            .join("workspace-owners")
            .join(format!("{DEFINITION}.json"));
        let before = fs::read(&owner).expect("second owner's record");
        let answer = dispatch(agents, node, json!(delayed)).await;
        assert_eq!(answer["error"]["code"], "workspace_stale");
        assert_eq!(fs::read_to_string(note).unwrap(), "second owner's contents");
        assert_eq!(fs::read(owner).unwrap(), before);
        assert_eq!(stored(&fixture.pool, SESSION).await, None);
    });
}

#[test]
fn fences_strictly_increase() {
    let seed = 9_000_000_000_000_000;
    let clock = FenceClock::seeded(seed);
    let first = clock.issue();
    assert!(first > seed, "the first fence must exceed its seed");
    assert!(clock.issue() > first, "fences must strictly increase");
}
