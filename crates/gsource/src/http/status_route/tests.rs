use std::ffi::OsString;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gobby_core::git_child::{GitExit, run_git};

use super::*;

const REMOTE_CHECKOUT: &str = "/synthetic/remote/checkout";
const LOCAL_MACHINE: Uuid = Uuid::from_u128(1);
const REMOTE_MACHINE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(3);

macro_rules! recorded {
    ($file:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/contracts/v3/catalog_src_http_status_",
            $file,
            ".json"
        ))
    };
}

fn response(recording: &str) -> (StatusCode, Value) {
    let case: Value = serde_json::from_str(recording).expect("SRC status corpus case");
    let response = &case["response"];
    let status = response["status"].as_u64().expect("recorded status");
    let status = StatusCode::from_u16(u16::try_from(status).expect("HTTP status width"))
        .expect("valid HTTP status");
    (status, response["body"].clone())
}

struct Port {
    target: Mutex<StatusTarget>,
    counts: Mutex<WorkspaceCounts>,
    online: AtomicBool,
    reply: Mutex<Option<RemoteGitStatus>>,
    queries: Mutex<Vec<(Option<Uuid>, Option<Uuid>)>>,
    count_scopes: Mutex<Vec<StatusScope>>,
    remote_reads: AtomicUsize,
}

impl Port {
    fn new(target: StatusTarget) -> Self {
        Self {
            target: Mutex::new(target),
            counts: Mutex::new(WorkspaceCounts::default()),
            online: AtomicBool::new(false),
            reply: Mutex::new(None),
            queries: Mutex::new(Vec::new()),
            count_scopes: Mutex::new(Vec::new()),
            remote_reads: AtomicUsize::new(0),
        }
    }

    fn set_reply(&self, branch: &str) {
        *self.reply.lock().expect("reply") = Some(RemoteGitStatus {
            current_branch: Some(branch.to_owned()),
            branch_count: 3,
            ahead: Some(2),
            behind: Some(1),
        });
    }
}

impl StatusPort for Port {
    async fn resolve_admitted(
        &self,
        machine_id: Option<Uuid>,
        project_id: Option<Uuid>,
    ) -> StatusTarget {
        self.queries
            .lock()
            .expect("selector calls")
            .push((machine_id, project_id));
        self.target.lock().expect("target").clone()
    }

    async fn workspace_counts(&self, scope: StatusScope) -> Option<WorkspaceCounts> {
        self.count_scopes
            .lock()
            .expect("trusted count scopes")
            .push(scope);
        Some(*self.counts.lock().expect("trusted counts"))
    }

    async fn connected(&self, machine_id: Uuid) -> bool {
        let target = self.target.lock().expect("target");
        let StatusTarget::Remote { scope, .. } = &*target else {
            panic!("only a remote target uses connection state")
        };
        assert_eq!(machine_id, scope.machine_id);
        self.online.load(Ordering::SeqCst)
    }

    async fn remote_git_status(
        &self,
        scope: StatusScope,
        checkout: &Path,
        timeout: Duration,
    ) -> Option<RemoteGitStatus> {
        let target = self.target.lock().expect("target");
        let StatusTarget::Remote {
            scope: admitted,
            checkout: admitted_checkout,
        } = &*target
        else {
            panic!("node read requires a remote target")
        };
        assert_eq!(scope, *admitted);
        assert_eq!(Some(checkout), admitted_checkout.as_deref());
        assert_eq!(timeout, Duration::from_secs(15));
        self.remote_reads.fetch_add(1, Ordering::SeqCst);
        self.reply.lock().expect("reply").clone()
    }
}

fn scope(machine_id: Uuid, project_id: Option<Uuid>) -> StatusScope {
    StatusScope {
        machine_id,
        project_id,
    }
}

fn remote() -> StatusTarget {
    StatusTarget::Remote {
        scope: scope(REMOTE_MACHINE, Some(PROJECT)),
        checkout: Some(REMOTE_CHECKOUT.into()),
    }
}

#[tokio::test]
async fn src_4485_dispatch_refusal_and_missing_inputs_match_corpus() {
    let denied = response(recorded!("unknown_machine"));
    for (target, expected) in [
        (
            StatusTarget::Refused {
                status: denied.0,
                body: denied.1.clone(),
            },
            denied,
        ),
        (
            StatusTarget::Remote {
                scope: scope(REMOTE_MACHINE, None),
                checkout: None,
            },
            response(recorded!("remote_machine_no_project")),
        ),
        (
            StatusTarget::Remote {
                scope: scope(REMOTE_MACHINE, Some(PROJECT)),
                checkout: None,
            },
            response(recorded!("remote_machine_no_checkout")),
        ),
    ] {
        let port = Port::new(target);
        let actual = StatusDispatcher::default()
            .get_status(&port, Some(REMOTE_MACHINE), Some(PROJECT))
            .await;
        assert_eq!(actual, expected);
        assert!(port.count_scopes.lock().expect("count calls").is_empty());
        assert_eq!(port.remote_reads.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn src_4485_dispatch_disconnected_and_refused_node_keep_trusted_counts() {
    let port = Port::new(remote());
    let status = StatusDispatcher::default();
    let expected = response(recorded!("remote_machine_disconnected"));
    assert_eq!(
        status
            .get_status(&port, Some(REMOTE_MACHINE), Some(PROJECT))
            .await,
        expected
    );
    assert_eq!(port.remote_reads.load(Ordering::SeqCst), 0);

    *port.counts.lock().expect("counts") = WorkspaceCounts {
        worktrees: 2,
        clones: 1,
    };
    port.online.store(true, Ordering::SeqCst);
    let actual = status
        .get_status(&port, Some(REMOTE_MACHINE), Some(PROJECT))
        .await;
    let (code, mut body) = expected;
    body["worktree_count"] = json!(2);
    body["clone_count"] = json!(1);
    assert_eq!(actual, (code, body));
    assert_eq!(port.remote_reads.load(Ordering::SeqCst), 1);
    port.set_reply("available-after-refusal");
    let (code, actual) = status
        .get_status(&port, Some(REMOTE_MACHINE), Some(PROJECT))
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(actual["current_branch"], "available-after-refusal");
    assert_eq!(port.remote_reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn src_4485_dispatch_remote_cache_expires_at_thirty_seconds_and_counts_refresh() {
    let port = Port::new(remote());
    let status = StatusDispatcher::default();
    port.online.store(true, Ordering::SeqCst);
    port.set_reply("initial");
    let now = Instant::now();
    let (code, first) = status
        .get_status_with_clock(&port, Some(REMOTE_MACHINE), Some(PROJECT), || now)
        .await;
    assert_eq!(
        (code, first),
        (
            StatusCode::OK,
            json!({
                "current_branch": "initial", "branch_count": 3, "ahead": 2, "behind": 1,
                "worktree_count": 0, "clone_count": 0, "repo_path": REMOTE_CHECKOUT,
            })
        )
    );
    *port.counts.lock().expect("counts") = WorkspaceCounts {
        worktrees: 2,
        clones: 1,
    };
    port.set_reply("updated");
    let (_, cached) = status
        .get_status_with_clock(&port, Some(REMOTE_MACHINE), Some(PROJECT), || {
            now + Duration::from_secs(29)
        })
        .await;
    assert_eq!(cached["current_branch"], "initial");
    assert_eq!(cached["worktree_count"], 2);
    assert_eq!(cached["clone_count"], 1);
    assert_eq!(port.remote_reads.load(Ordering::SeqCst), 1);
    let (_, expired) = status
        .get_status_with_clock(&port, Some(REMOTE_MACHINE), Some(PROJECT), || {
            now + Duration::from_secs(30)
        })
        .await;
    assert_eq!(expired["current_branch"], "updated");
    assert_eq!(port.remote_reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn src_4485_dispatch_disconnect_invalidates_and_scope_uses_admitted_identity() {
    let port = Port::new(remote());
    let status = StatusDispatcher::default();
    let now = Instant::now();
    let raw_id = Uuid::from_u128(4);
    port.online.store(true, Ordering::SeqCst);
    port.set_reply("before-disconnect");
    let (code, first) = status
        .get_status_with_clock(&port, Some(raw_id), Some(raw_id), || now)
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(first["current_branch"], "before-disconnect");
    assert_eq!(
        *port.queries.lock().expect("selectors"),
        [(Some(raw_id), Some(raw_id))]
    );
    assert_eq!(
        *port.count_scopes.lock().expect("counts"),
        [scope(REMOTE_MACHINE, Some(PROJECT))]
    );

    port.online.store(false, Ordering::SeqCst);
    assert_eq!(
        status
            .get_status_with_clock(&port, Some(raw_id), Some(raw_id), || now)
            .await,
        response(recorded!("remote_machine_disconnected"))
    );
    port.online.store(true, Ordering::SeqCst);
    port.set_reply("after-reconnect");
    let (_, reconnected) = status
        .get_status_with_clock(&port, Some(raw_id), Some(raw_id), || now)
        .await;
    assert_eq!(reconnected["current_branch"], "after-reconnect");

    *port.target.lock().expect("target") = StatusTarget::Remote {
        scope: scope(REMOTE_MACHINE, Some(raw_id)),
        checkout: Some(REMOTE_CHECKOUT.into()),
    };
    port.set_reply("different-project");
    let (_, other) = status
        .get_status_with_clock(&port, Some(raw_id), Some(raw_id), || now)
        .await;
    assert_eq!(other["current_branch"], "different-project");
    assert_eq!(port.remote_reads.load(Ordering::SeqCst), 3);
}

fn git(root: &Path, args: &[&str]) {
    let output = run_git(
        root,
        &args.iter().map(OsString::from).collect::<Vec<_>>(),
        None,
        Duration::from_secs(10),
    )
    .expect("fixture Git invocation");
    assert_eq!(output.status, GitExit::Code(0), "fixture command {args:?}");
}

#[tokio::test]
async fn src_4485_dispatch_local_git_status_is_cached_but_counts_are_not() {
    let checkout = tempfile::tempdir().expect("fixture checkout");
    git(
        checkout.path(),
        &["init", "--initial-branch=main", "--template="],
    );
    git(
        checkout.path(),
        &[
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--no-gpg-sign",
            "--allow-empty",
            "-m",
            "Initial commit",
        ],
    );
    let port = Port::new(StatusTarget::Local {
        scope: scope(LOCAL_MACHINE, Some(PROJECT)),
        checkout: Some(checkout.path().to_path_buf()),
    });
    let status = StatusDispatcher::default();
    let now = Instant::now();
    let first = status
        .get_status_with_clock(&port, None, Some(PROJECT), || now)
        .await;
    assert_eq!(
        first,
        (
            StatusCode::OK,
            json!({
                "current_branch": "main", "branch_count": 1, "ahead": null, "behind": null,
                "worktree_count": 0, "clone_count": 0, "repo_path": checkout.path().to_string_lossy(),
            })
        )
    );

    git(checkout.path(), &["branch", "new-branch"]);
    *port.counts.lock().expect("counts") = WorkspaceCounts {
        worktrees: 5,
        clones: 2,
    };
    let (_, cached) = status
        .get_status_with_clock(&port, None, Some(PROJECT), || now + Duration::from_secs(29))
        .await;
    assert_eq!(cached["branch_count"], 1);
    assert_eq!(cached["worktree_count"], 5);
    assert_eq!(cached["clone_count"], 2);
    let (_, refreshed) = status
        .get_status_with_clock(&port, None, Some(PROJECT), || now + Duration::from_secs(30))
        .await;
    assert_eq!(refreshed["branch_count"], 2);
    assert_eq!(port.remote_reads.load(Ordering::SeqCst), 0);
}
