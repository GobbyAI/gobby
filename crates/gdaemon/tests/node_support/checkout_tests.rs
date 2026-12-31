//! #24378: checkout registration is triggered by the real forwarded hook path.

pub(super) use crate::node_support::{fake_hub, node_home};

use anyhow::Result;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use fake_hub::{FakeHub, RecordedRequest};
use gobby_core::api_key_format;
use gobby_daemon::{front_door::FrontDoor, node_commands::CONTRACT_VERSION};
use node_home::{NODE_KEY, NodeHome};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;

const HOOK: &str = "/api/hooks/execute";
const CHECKOUTS: &str = "/api/nodes/checkouts";
const PROJECT: &str = "763c1ccf-67cf-4f40-a025-b9024accc14b";
const OUTER_PROJECT: &str = "8020a3ca-cb22-47af-b3ee-bc28c5c74e43";
const READER_KEY_BYTES: [u8; 32] = [7; 32];

#[derive(Clone, Default)]
struct CheckoutReads {
    count: Arc<AtomicUsize>,
    before_read: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CheckoutReads {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "gobby.projects.checkout_read" {
            let previous = self.count.fetch_add(1, Ordering::Relaxed);
            if previous == 0
                && let Some(before_read) = &self.before_read
            {
                before_read();
            }
        }
    }
}

async fn observed_read(
    door: &FrontDoor,
    request: Request<Body>,
) -> Result<(axum::response::Response, usize)> {
    observed_read_with(door, request, CheckoutReads::default()).await
}

async fn observed_read_with(
    door: &FrontDoor,
    request: Request<Body>,
    reads: CheckoutReads,
) -> Result<(axum::response::Response, usize)> {
    let subscriber = tracing_subscriber::registry().with(reads.clone());
    let response = door
        .handle(request, "127.0.0.1:12345".parse()?, false)
        .with_subscriber(subscriber)
        .await;
    Ok((response, reads.count.load(Ordering::Relaxed)))
}

fn file_request(uri: String) -> Result<Request<Body>> {
    let key = api_key_format::encode(&READER_KEY_BYTES);
    Ok(Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("authorization", format!("Bearer {key}"))
        .body(Body::empty())?)
}

fn project_root(path: &Path, id: &str) -> Result<PathBuf> {
    fs::create_dir_all(path.join(".gobby"))?;
    fs::write(
        path.join(".gobby/project.json"),
        serde_json::to_vec(&json!({"id":id}))?,
    )?;
    Ok(fs::canonicalize(path)?)
}

async fn hook(node: &NodeHome, cwd: &Path, envelope: &str) -> Result<(StatusCode, Value)> {
    hook_with_key(node, cwd, envelope, NODE_KEY).await
}

async fn hook_with_key(
    node: &NodeHome,
    cwd: &Path,
    envelope: &str,
    key: &str,
) -> Result<(StatusCode, Value)> {
    let payload = json!({
        "hook_type":"pre_tool_use", "response_capability":"hook-response.v1",
        "input_data":{"cwd":cwd, "tool_name":"Read", "tool_input":{"file_path":"README.md"}},
    });
    let request = Request::builder()
        .method(Method::POST)
        .uri(HOOK)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .header("x-gobby-envelope-id", envelope)
        .body(Body::from(serde_json::to_vec(&payload)?))?;
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        FrontDoor::node(node.node.clone(), false).handle(
            request,
            "127.0.0.1:12345".parse()?,
            false,
        ),
    )
    .await
    .expect("hook forwarding must not wait for checkout registration");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

fn registrations(hub: &FakeHub) -> Vec<RecordedRequest> {
    hub.requests()
        .into_iter()
        .filter(|r| r.path == CHECKOUTS)
        .collect()
}

async fn wait_for_registrations(hub: &FakeHub, count: usize) -> Vec<RecordedRequest> {
    let observed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let requests = registrations(hub);
            if requests.len() >= count {
                return requests;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        observed.is_ok(),
        "forwarded hook did not register its checkout; requests={:?}",
        hub.requests()
    );
    observed.unwrap()
}

async fn wait_until_registered(node: &NodeHome, root: &Path) {
    let registered = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if node.node.agents.registered.lock().await.contains_key(root) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        registered.is_ok(),
        "successful registration was not remembered for {root:?}"
    );
}

async fn assert_registration_count(hub: &FakeHub, expected: usize) {
    let extra = tokio::time::timeout(Duration::from_millis(100), async {
        loop {
            if registrations(hub).len() > expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        extra.is_err(),
        "unexpected background registration: {:?}",
        registrations(hub)
    );
    assert_eq!(registrations(hub).len(), expected);
}

fn assert_registration(request: &RecordedRequest, root: &Path, id: &str) {
    assert_eq!(request.method, Method::POST);
    assert_eq!(
        request.headers["authorization"],
        format!("Bearer {NODE_KEY}")
    );
    assert_eq!(
        request.body,
        json!({"v":CONTRACT_VERSION, "project_id":id, "root_path":root})
    );
}

#[tokio::test]
async fn checkout_registered_on_first_hook() -> Result<()> {
    let hub = FakeHub::start().await?;
    let node = NodeHome::new(&hub)?;
    let tree = tempfile::tempdir()?;
    let outer = project_root(tree.path(), OUTER_PROJECT)?;
    let root = project_root(&outer.join("nested-project"), PROJECT)?;
    let cwd = root.join("src/deeper");
    fs::create_dir_all(&cwd)?;
    let refusal = json!({"code":"hook_refused", "message":"fixture refuses hook, not checkout"});
    hub.script(HOOK, vec![(StatusCode::FORBIDDEN, refusal.clone()); 4]);
    hub.script(
        CHECKOUTS,
        vec![(
            StatusCode::CREATED,
            json!({"root_path":root, "created":true}),
        )],
    );
    let (entered, release) = hub.pause_next(CHECKOUTS);

    // The registration is held on the hub. The hook must still return its own refusal.
    let (status, response) = hook(&node, &cwd, "checkout-first").await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(response, refusal);
    let attempted = tokio::time::timeout(Duration::from_secs(3), entered).await;
    assert!(
        attempted.is_ok(),
        "first refused hook never attempted checkout registration"
    );
    attempted
        .unwrap()
        .expect("registration barrier was reached");
    let requests = registrations(&hub);
    assert_eq!(requests.len(), 1);
    assert_registration(&requests[0], &root, PROJECT);
    assert!(
        !node.node.agents.registered.lock().await.contains_key(&root),
        "a request is not cached before a 2xx"
    );
    release.send(()).expect("release registration response");
    wait_until_registered(&node, &root).await;

    for (cwd, envelope) in [
        (&root, "checkout-repeat-root"),
        (&cwd, "checkout-repeat-child"),
        (&root, "checkout-repeat-again"),
    ] {
        assert_eq!(hook(&node, cwd, envelope).await?.0, StatusCode::FORBIDDEN);
    }
    assert_registration_count(&hub, 1).await;
    assert_eq!(
        hub.requests().iter().filter(|r| r.path == HOOK).count(),
        4,
        "all hooks were actually forwarded"
    );
    hub.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn checkout_registration_retries_and_skips_workspaces() -> Result<()> {
    let hub = FakeHub::start().await?;
    let node = NodeHome::new(&hub)?;
    let tree = tempfile::tempdir()?;
    let root = project_root(&tree.path().join("checkout"), PROJECT)?;
    hub.script(HOOK, vec![(StatusCode::OK, json!({"decision":"allow"})); 7]);
    hub.script(
        CHECKOUTS,
        vec![
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code":"temporary_failure"}),
            ),
            (StatusCode::OK, json!({"root_path":root, "created":false})),
        ],
    );
    assert_eq!(hook(&node, &root, "retry-first").await?.0, StatusCode::OK);
    let first = wait_for_registrations(&hub, 1).await;
    assert_registration(&first[0], &root, PROJECT);
    assert!(
        !node.node.agents.registered.lock().await.contains_key(&root),
        "failed registration must remain retryable"
    );
    assert_eq!(
        hook(&node, &root, "retry-next-hook").await?.0,
        StatusCode::OK
    );
    let retry = wait_for_registrations(&hub, 2).await;
    assert_registration(&retry[1], &root, PROJECT);
    wait_until_registered(&node, &root).await;
    assert_eq!(
        hook(&node, &root, "retry-after-success").await?.0,
        StatusCode::OK
    );

    for (kind, envelope) in [("worktrees", "skip-worktree"), ("clones", "skip-clone")] {
        let workspace = project_root(
            &node.home.path().join(kind).join(PROJECT).join("run"),
            PROJECT,
        )?;
        let cwd = workspace.join("src");
        fs::create_dir_all(&cwd)?;
        assert_eq!(hook(&node, &cwd, envelope).await?.0, StatusCode::OK);
        assert!(
            !node
                .node
                .agents
                .registered
                .lock()
                .await
                .contains_key(&workspace)
        );
    }
    let unmarked = tree.path().join("without-project-marker");
    fs::create_dir_all(&unmarked)?;
    assert_eq!(
        hook(&node, &unmarked, "skip-no-marker").await?.0,
        StatusCode::OK
    );
    // A similarly named sibling is an ordinary checkout, not a managed workspace.
    let sibling = project_root(&node.home.path().join("worktrees-sibling"), PROJECT)?;
    hub.script(
        CHECKOUTS,
        vec![(StatusCode::OK, json!({"root_path":sibling, "created":true}))],
    );
    assert_eq!(
        hook(&node, &sibling, "register-prefix-sibling").await?.0,
        StatusCode::OK
    );
    let all = wait_for_registrations(&hub, 3).await;
    wait_until_registered(&node, &sibling).await;
    assert_eq!(all.len(), 3, "workspace or unmarked cwd was registered");
    assert_registration(&all[2], &sibling, PROJECT);
    assert_registration_count(&hub, 3).await;
    assert_eq!(hub.requests().iter().filter(|r| r.path == HOOK).count(), 7);
    hub.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn concurrent_unregistered_hooks_register_once() -> Result<()> {
    let hub = FakeHub::start().await?;
    let node = NodeHome::new(&hub)?;
    let tree = tempfile::tempdir()?;
    let root = project_root(&tree.path().join("checkout"), PROJECT)?;
    let cwd = root.join("src");
    fs::create_dir_all(&cwd)?;
    hub.script(HOOK, vec![(StatusCode::OK, json!({"decision":"allow"})); 2]);
    hub.script(
        CHECKOUTS,
        vec![
            (
                StatusCode::CREATED,
                json!({"root_path":root, "created":true})
            );
            2
        ],
    );
    let (entered, release) = hub.pause_next(CHECKOUTS);
    assert_eq!(
        hook(&node, &root, "concurrent-first").await?.0,
        StatusCode::OK
    );
    let attempted = tokio::time::timeout(Duration::from_secs(3), entered).await;
    assert!(
        attempted.is_ok(),
        "first registration never reached the hub"
    );
    attempted
        .unwrap()
        .expect("registration barrier was reached");
    // The first registration is still held. A second hook from the same root must not POST again.
    assert_eq!(
        hook(&node, &cwd, "concurrent-second").await?.0,
        StatusCode::OK
    );
    assert_registration_count(&hub, 1).await;
    release.send(()).expect("release registration response");
    wait_until_registered(&node, &root).await;
    assert_registration_count(&hub, 1).await;
    hub.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn authenticated_pass_through_hook_registers_checkout() -> Result<()> {
    let hub = FakeHub::start().await?;
    let node = NodeHome::new(&hub)?;
    let tree = tempfile::tempdir()?;
    let root = project_root(&tree.path().join("checkout"), PROJECT)?;
    hub.script(HOOK, vec![(StatusCode::OK, json!({"decision":"allow"}))]);
    hub.script(
        CHECKOUTS,
        vec![(
            StatusCode::CREATED,
            json!({"root_path":root, "created":true}),
        )],
    );
    // No hook-response capability and no envelope ID: the hook takes the pass-through branch.
    let payload = json!({
        "hook_type":"pre_tool_use",
        "input_data":{"cwd":root, "tool_name":"Read", "tool_input":{"file_path":"README.md"}},
    });
    let request = Request::builder()
        .method(Method::POST)
        .uri(HOOK)
        .header("authorization", format!("Bearer {NODE_KEY}"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&payload)?))?;
    let response = FrontDoor::node(node.node.clone(), false)
        .handle(request, "127.0.0.1:12345".parse()?, false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let requests = wait_for_registrations(&hub, 1).await;
    assert_registration(&requests[0], &root, PROJECT);
    wait_until_registered(&node, &root).await;
    hub.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn registered_node_checkout_serves_tree_text_and_image() -> Result<()> {
    assert_eq!(check_registered_node_checkout(false).await?, 3);
    Ok(())
}

#[tokio::test]
async fn restarted_node_checkout_serves_tree_text_and_image() -> Result<()> {
    assert_eq!(check_registered_node_checkout(true).await?, 3);
    Ok(())
}

async fn check_registered_node_checkout(restart: bool) -> Result<usize> {
    let hub = FakeHub::start().await?;
    let machine = uuid::Uuid::new_v4();
    let node = NodeHome::with_projects(&hub, machine)?;
    let tree = tempfile::tempdir()?;
    let root = project_root(&tree.path().join("checkout"), PROJECT)?;
    fs::create_dir(root.join("docs"))?;
    fs::write(root.join("docs/guide.txt"), "node checkout content")?;
    let image = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
    fs::write(root.join("docs/diagram.svg"), image)?;

    hub.script(
        HOOK,
        vec![(StatusCode::FORBIDDEN, json!({"detail":"fixture hook"}))],
    );
    hub.script(
        CHECKOUTS,
        vec![(StatusCode::CREATED, json!({"root_path":root}))],
    );
    assert_eq!(
        hook(&node, &root, "checkout-files").await?.0,
        StatusCode::FORBIDDEN
    );
    wait_until_registered(&node, &root).await;
    let node = if restart {
        let node = node.restart()?;
        assert!(node.node.agents.registered.lock().await.is_empty());
        node
    } else {
        node
    };

    let admission = gobby_core::admission::NODE_ADMISSION_PATH;
    let allowed = json!({
        "admitted": true, "class": "operator", "user_id": "fixture-operator",
        "project_id": PROJECT, "session_id": null, "machine_id": machine,
        "checkout": {"root_path": root},
    });
    hub.script(admission, vec![(StatusCode::OK, allowed); 3]);
    let door = FrontDoor::node(node.node.clone(), false);
    let mut wrong_statuses = Vec::new();

    for (route, operation, path) in [
        ("tree", "files.tree", "docs"),
        ("read", "files.read", "docs/guide.txt"),
        ("image", "files.image", "docs/diagram.svg"),
    ] {
        let request = file_request(format!(
            "/api/files/{route}?project_id={PROJECT}&path={path}"
        ))?;
        let (response, reads) = observed_read(&door, request).await?;
        if response.status() != StatusCode::OK {
            wrong_statuses.push((operation, response.status()));
            continue;
        }
        assert_eq!(reads, 1, "{operation} reaches the checkout content reader");
        let content_type = response.headers()[axum::http::header::CONTENT_TYPE].clone();
        let body = to_bytes(response.into_body(), 1024 * 1024).await?;
        match route {
            "tree" => {
                let listing: Vec<Value> = serde_json::from_slice(&body)?;
                let names: Vec<_> = listing.iter().map(|entry| entry["name"].as_str()).collect();
                assert_eq!(names, [Some("diagram.svg"), Some("guide.txt")]);
            }
            "read" => {
                let file: Value = serde_json::from_slice(&body)?;
                assert_eq!(file["content"], "node checkout content");
            }
            "image" => {
                assert_eq!(content_type, "image/svg+xml");
                assert_eq!(body.as_ref(), image);
            }
            _ => unreachable!("fixture has three checkout read routes"),
        }

        let questions: Vec<_> = hub
            .requests()
            .into_iter()
            .filter(|r| r.path == admission)
            .collect();
        assert_eq!(
            questions.last().expect("hub admission question").body["operation"],
            operation
        );
        assert_eq!(
            questions.last().expect("hub admission question").body["project_id"],
            PROJECT
        );
        let credential = &questions.last().expect("hub admission question").body["credential"];
        assert_eq!(credential["kind"], "api_key");
        assert!(
            credential["sha256"].as_str()
                == Some(api_key_format::hash(&api_key_format::encode(&READER_KEY_BYTES)).as_str()),
            "the admission question must carry the reader credential digest"
        );
    }
    assert!(
        wrong_statuses.is_empty(),
        "expected 200: {wrong_statuses:?}"
    );
    let requests = hub.requests();
    let admissions = requests
        .iter()
        .filter(|request| request.path == admission)
        .count();
    assert!(
        requests
            .iter()
            .all(|request| !request.path.starts_with("/api/files/"))
    );
    hub.shutdown().await;
    Ok(admissions)
}

#[test]
fn file_tree_uses_the_shared_cookie_authorities() -> Result<()> {
    use crate::admission_cookie::run_database;
    use crate::project_admission::checkout_cookies::{Cookies, MACHINE_ID, PROJECT_ID};

    let Some((run, mut client)) = run_database() else {
        return Ok(());
    };
    let tree = tempfile::tempdir()?;
    let root = project_root(&tree.path().join("checkout"), PROJECT_ID)?;
    fs::create_dir(root.join("docs"))?;
    fs::write(root.join("docs/guide.txt"), "fixture contents")?;
    let cookies = Cookies::seed(&mut client, root.to_str().expect("UTF-8 fixture path"));

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let hub = FakeHub::with_routes(cookies.hub_routes(run.url()).await).await?;
            let node = NodeHome::with_projects_key(&hub, MACHINE_ID.parse()?, &cookies.node_key)?;
            hub.script(
                HOOK,
                vec![(StatusCode::FORBIDDEN, json!({"detail":"fixture hook"}))],
            );
            hub.script(
                CHECKOUTS,
                vec![(StatusCode::CREATED, json!({"root_path":root}))],
            );
            assert_eq!(
                hook_with_key(
                    &node,
                    &root,
                    "checkout-cookie-authorities",
                    &cookies.node_key
                )
                .await?
                .0,
                StatusCode::FORBIDDEN
            );
            wait_until_registered(&node, &root).await;
            let door = FrontDoor::node(node.node.clone(), false);
            for (label, token, admitted) in cookies.cases {
                let request = Request::builder()
                    .uri(format!("/api/files/tree?project_id={PROJECT_ID}&path=docs"))
                    .header("cookie", format!("gobby_session={token}"))
                    .body(Body::empty())?;
                let (response, reads) = observed_read(&door, request).await?;
                let status = response.status();
                let body: Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
                if admitted {
                    assert_eq!(status, StatusCode::OK, "{label}");
                    assert_eq!(reads, 1, "{label} enters the held checkout reader");
                    assert_eq!(body[0]["name"], "guide.txt", "{label}");
                } else {
                    assert_eq!(status, StatusCode::FORBIDDEN, "{label}");
                    assert_eq!(body["code"], "node_admission_refused", "{label}");
                    assert_eq!(reads, 0, "{label} cannot enter the checkout reader");
                }
            }
            assert!(hub.requests().iter().all(|r| r.path != "/api/files/tree"));
            hub.shutdown().await;
            Ok(())
        })
}

#[tokio::test]
async fn node_relays_file_write_and_git_routes_to_the_hub() -> Result<()> {
    let hub = FakeHub::start().await?;
    let node = NodeHome::with_projects(&hub, uuid::Uuid::new_v4())?;
    let tree = tempfile::tempdir()?;
    let root = project_root(&tree.path().join("checkout"), PROJECT)?;
    let file = root.join("guide.txt");
    fs::write(&file, "node content")?;
    hub.script(
        HOOK,
        vec![(StatusCode::FORBIDDEN, json!({"detail":"fixture hook"}))],
    );
    hub.script(
        CHECKOUTS,
        vec![(StatusCode::CREATED, json!({"root_path":root}))],
    );
    assert_eq!(
        hook(&node, &root, "checkout-hub-only").await?.0,
        StatusCode::FORBIDDEN
    );
    wait_until_registered(&node, &root).await;

    let door = FrontDoor::node(node.node.clone(), false);
    let write = json!({"project_id": PROJECT, "path": "guide.txt", "content": "new content"});
    for (method, path, body) in [
        (
            Method::POST,
            "/api/files/write",
            Body::from(write.to_string()),
        ),
        (Method::GET, "/api/files/git-status", Body::empty()),
        (Method::GET, "/api/files/git-diff", Body::empty()),
    ] {
        let refused = json!({"detail": "fixture hub refusal", "path": path});
        hub.script(path, vec![(StatusCode::FORBIDDEN, refused.clone())]);
        let request = Request::builder()
            .method(method.clone())
            .uri(format!("{path}?project_id={PROJECT}&path=guide.txt"))
            .header("content-type", "application/json")
            .body(body)?;
        let (response, reads) = observed_read(&door, request).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        let answer: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
        assert_eq!(answer, refused, "{path} preserves the hub refusal");
        assert_eq!(reads, 0, "{path} never enters the node checkout reader");
        let requests = hub.requests();
        let seen: Vec<_> = requests
            .iter()
            .filter(|request| request.path == path)
            .collect();
        assert_eq!(seen.len(), 1, "{path} relays exactly once");
        assert_eq!(seen[0].method, method);
        if method == Method::POST {
            assert_eq!(seen[0].body, write);
        }
        assert_eq!(fs::read_to_string(&file)?, "node content");
    }
    assert!(
        hub.requests()
            .iter()
            .all(|r| r.path != gobby_core::admission::NODE_ADMISSION_PATH)
    );
    hub.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn node_checkout_reads_require_the_admitted_local_binding() -> Result<()> {
    let hub = FakeHub::start().await?;
    let machine = uuid::Uuid::new_v4();
    let node = NodeHome::with_projects(&hub, machine)?;
    let tree = tempfile::tempdir()?;
    let root = project_root(&tree.path().join("checkout"), PROJECT)?;
    let unregistered = project_root(&tree.path().join("unregistered"), OUTER_PROJECT)?;
    let oversized = project_root(&tree.path().join("oversized-marker"), PROJECT)?;
    let marker = oversized.join(".gobby/project.json");
    let mut marker_bytes = fs::read(&marker)?;
    marker_bytes.resize(1024 * 1024 + 1, b' ');
    fs::write(marker, marker_bytes)?;
    let child = root.join("child-without-marker");
    fs::create_dir(&child)?;
    for directory in [&root, &unregistered, &child] {
        fs::write(directory.join("protected.txt"), "private content")?;
        fs::write(
            directory.join("protected.svg"),
            "<svg>private content</svg>",
        )?;
    }
    std::os::unix::fs::symlink(&unregistered, root.join("escape"))?;
    hub.script(
        HOOK,
        vec![(StatusCode::FORBIDDEN, json!({"detail":"fixture hook"}))],
    );
    hub.script(
        CHECKOUTS,
        vec![(StatusCode::CREATED, json!({"root_path":root}))],
    );
    assert_eq!(
        hook(&node, &root, "checkout-file-binding").await?.0,
        StatusCode::FORBIDDEN
    );
    wait_until_registered(&node, &root).await;

    let admission = gobby_core::admission::NODE_ADMISSION_PATH;
    let admitted = |project: &str, owner: uuid::Uuid, checkout: Option<&Path>| {
        let mut reply = json!({
            "admitted": true, "class": "operator", "user_id": "fixture-operator",
            "project_id": project, "session_id": null, "machine_id": owner,
        });
        if let Some(root) = checkout {
            reply["checkout"] = json!({"root_path": root});
        }
        reply
    };
    let door = FrontDoor::node(node.node.clone(), false);
    let mut wrong_statuses = Vec::new();
    let mut malformed = admitted(PROJECT, machine, None);
    malformed["checkout"] = json!({"root_path": 17});
    let cases = [
        (
            "refused",
            PROJECT,
            json!({"admitted":false}),
            false,
            StatusCode::FORBIDDEN,
        ),
        (
            "different project",
            PROJECT,
            admitted(OUTER_PROJECT, machine, Some(&unregistered)),
            false,
            StatusCode::FORBIDDEN,
        ),
        (
            "different machine",
            PROJECT,
            admitted(PROJECT, uuid::Uuid::new_v4(), Some(&root)),
            false,
            StatusCode::FORBIDDEN,
        ),
        (
            "unregistered project",
            OUTER_PROJECT,
            admitted(OUTER_PROJECT, machine, None),
            false,
            StatusCode::CONFLICT,
        ),
        (
            "stale checkout binding",
            PROJECT,
            admitted(PROJECT, machine, Some(&unregistered)),
            false,
            StatusCode::CONFLICT,
        ),
        (
            "ancestor would be a different root",
            PROJECT,
            admitted(PROJECT, machine, Some(&child)),
            false,
            StatusCode::CONFLICT,
        ),
        (
            "oversized checkout marker",
            PROJECT,
            admitted(PROJECT, machine, Some(&oversized)),
            false,
            StatusCode::CONFLICT,
        ),
        (
            "malformed checkout binding",
            PROJECT,
            malformed,
            false,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            "symlink escape",
            PROJECT,
            admitted(PROJECT, machine, Some(&root)),
            true,
            StatusCode::FORBIDDEN,
        ),
    ];
    for (label, project, reply, escape, status) in cases {
        hub.script(admission, vec![(StatusCode::OK, reply); 3]);
        for (route, direct, linked) in [
            ("tree", "", "escape"),
            ("read", "protected.txt", "escape/protected.txt"),
            ("image", "protected.svg", "escape/protected.svg"),
        ] {
            let path = if escape { linked } else { direct };
            let request = file_request(format!(
                "/api/files/{route}?project_id={project}&path={path}"
            ))?;
            let (response, reads) = observed_read(&door, request).await?;
            if response.status() != status {
                wrong_statuses.push((route, label, status, response.status()));
                continue;
            }
            if !escape {
                assert_eq!(
                    reads, 0,
                    "{route}: {label} reached the checkout content reader"
                );
            }
            let body = to_bytes(response.into_body(), 1024 * 1024).await?;
            let body = std::str::from_utf8(&body)?;
            assert!(!body.contains("private content"), "{route}: {label}");
            assert!(
                !body.contains(unregistered.to_str().expect("fixture path")),
                "{route}: {label}"
            );
        }
    }
    assert!(
        wrong_statuses.is_empty(),
        "unexpected statuses: {wrong_statuses:?}"
    );

    let marker_bytes = fs::metadata(root.join(".gobby/project.json"))?.len();
    for (limit, expected) in [
        (marker_bytes, StatusCode::OK),
        (marker_bytes - 1, StatusCode::CONFLICT),
    ] {
        let mut reply = admitted(PROJECT, machine, Some(&root));
        reply["checkout"]["marker_max_bytes"] = json!(limit);
        hub.script(admission, vec![(StatusCode::OK, reply)]);
        let request = file_request(format!(
            "/api/files/read?project_id={PROJECT}&path=protected.txt"
        ))?;
        let (response, reads) = observed_read(&door, request).await?;
        assert_eq!(
            response.status(),
            expected,
            "configured marker limit {limit}"
        );
        let body = to_bytes(response.into_body(), 1024 * 1024).await?;
        let body = std::str::from_utf8(&body)?;
        if expected == StatusCode::OK {
            assert!(body.contains("private content"));
        } else {
            assert_eq!(reads, 0);
            assert!(!body.contains("private content"));
        }
    }

    let requests = hub.requests();
    assert_eq!(requests.iter().filter(|r| r.path == admission).count(), 29);
    assert!(requests.iter().all(|r| !r.path.starts_with("/api/files/")));
    hub.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn node_checkout_read_does_not_follow_a_replaced_root() -> Result<()> {
    let hub = FakeHub::start().await?;
    let machine = uuid::Uuid::new_v4();
    let node = NodeHome::with_projects(&hub, machine)?;
    let tree = tempfile::tempdir()?;
    let root = project_root(&tree.path().join("checkout"), PROJECT)?;
    let replacement = project_root(&tree.path().join("replacement"), OUTER_PROJECT)?;
    let retired = tree.path().join("retired");
    fs::write(root.join("protected.txt"), "admitted checkout")?;
    fs::write(replacement.join("protected.txt"), "replacement checkout")?;
    hub.script(
        gobby_core::admission::NODE_ADMISSION_PATH,
        vec![(
            StatusCode::OK,
            json!({
                "admitted": true, "class": "operator", "user_id": "fixture-operator",
                "project_id": PROJECT, "session_id": null, "machine_id": machine,
                "checkout": {"root_path": root},
            }),
        )],
    );

    let reads = CheckoutReads {
        before_read: Some(Arc::new(move || {
            fs::rename(&root, &retired).expect("retire verified checkout");
            fs::rename(&replacement, &root).expect("install another checkout at that path");
        })),
        ..CheckoutReads::default()
    };
    let request = file_request(format!(
        "/api/files/read?project_id={PROJECT}&path=protected.txt"
    ))?;
    let door = FrontDoor::node(node.node.clone(), false);
    let (response, reads) = observed_read_with(&door, request, reads).await?;
    let status = response.status();
    assert_eq!(
        reads, 1,
        "the substitution barrier was missed, status {status}"
    );
    let body = to_bytes(response.into_body(), 1024 * 1024).await?;
    if status == StatusCode::OK {
        let file: Value = serde_json::from_slice(&body)?;
        assert_eq!(file["content"], "admitted checkout");
    } else {
        assert!(matches!(
            status,
            StatusCode::FORBIDDEN | StatusCode::CONFLICT | StatusCode::NOT_FOUND
        ));
        assert!(!std::str::from_utf8(&body)?.contains("replacement checkout"));
    }
    assert!(
        hub.requests()
            .iter()
            .all(|request| !request.path.starts_with("/api/files/"))
    );
    hub.shutdown().await;
    Ok(())
}
