//! The hook project path every pass reads (hooks.py:489-497, git_utils.py:373-419,
//! hook_project_path.py:41-111): the first candidate inside a git worktree, then the admitted
//! machine's checkout rows. The resolved path is written to the event metadata, which the pass
//! copies into its data (core.py:266-272).

#[path = "support/driver_cases.rs"]
pub mod driver_cases;

use std::collections::HashMap;
use std::future::ready;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use driver_cases::*;
use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver,
};
use gobby_workflows::engine::native_driver::CheckoutRoots;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use gobby_workflows::seams::{
    NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x0c0_0001);
const SESSION: Uuid = Uuid::from_u128(0x0c0_0002);
const NODE: Uuid = Uuid::from_u128(0x0c0_0003);
/// `GLOBAL_PROJECT_ID`, one of `CHECKOUT_FREE_PROJECT_IDS` (projects.py:20-31).
const CHECKOUT_FREE: Uuid = Uuid::from_u128(2);

/// What the lifecycle saw of the prepared event's project path.
#[derive(Debug, Clone, PartialEq)]
struct SeenPath {
    metadata: Option<Value>,
    data: Option<Value>,
}

struct RecordPath {
    seen: Arc<Mutex<Vec<SeenPath>>>,
    note: ObserveNote,
}

impl DriverLifecycle for RecordPath {
    fn run<'a>(
        &'a self,
        context: LifecycleContext<'a>,
        pass: &'a mut dyn PassRunner,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.seen.lock().expect("fixture seen").push(SeenPath {
            metadata: context.event.metadata.get("project_path").cloned(),
            data: context.event.data.get("project_path").cloned(),
        });
        self.note.run(context, pass)
    }
}

/// Scripted checkout rows, keyed by origin and the overlay asked for.
#[derive(Default)]
struct Rows {
    primary: HashMap<String, String>,
    overlays: HashMap<String, String>,
    error: Option<DriverError>,
    asked: Mutex<Vec<(EpochScope, Uuid, Option<String>)>>,
}

fn origin_key(origin: EpochScope) -> String {
    match origin {
        EpochScope::Local => "local".into(),
        EpochScope::Remote(machine) => machine.to_string(),
    }
}

struct RowStore(Arc<Rows>);

impl DriverStore for RowStore {
    fn checkout_roots<'a>(
        &'a self,
        origin: EpochScope,
        project_id: Uuid,
        overlay: Option<&'a str>,
    ) -> BoxFut<'a, Result<CheckoutRoots, DriverError>> {
        let rows = &self.0;
        rows.asked.lock().expect("fixture asked").push((
            origin,
            project_id,
            overlay.map(str::to_owned),
        ));
        let answer = match rows.error {
            Some(error) => Err(error),
            None => Ok(CheckoutRoots {
                primary: rows.primary.get(&origin_key(origin)).cloned(),
                overlay: overlay.and_then(|path| rows.overlays.get(path).cloned()),
            }),
        };
        Box::pin(ready(answer))
    }

    fn load(&self, _session_id: Uuid) -> BoxFut<'_, Result<Map<String, Value>, DriverError>> {
        Box::pin(ready(Ok(Map::new())))
    }

    fn merge<'a>(
        &'a self,
        _session_id: Uuid,
        _changes: &'a Map<String, Value>,
        _claims: &'a ClaimMerge,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(ready(Ok(())))
    }

    fn audit<'a>(
        &'a self,
        _session_id: Uuid,
        _step: &'a str,
        _tool_name: &'a str,
        _rows: &'a [BlockAuditRow<'a>],
    ) -> BoxFut<'a, ()> {
        Box::pin(ready(()))
    }
}

/// A node that knows where each git worktree tops out. The directory test before `rev-parse`
/// is the hub's own (git_utils.py:388), so the node is never asked for path facts; only the
/// `rev-parse` goes to the node (daemon_git.py:460-519).
#[derive(Clone, Default)]
struct NodeTree {
    toplevels: HashMap<String, String>,
    /// Directories whose `rev-parse` times out.
    slow: Vec<String>,
}

impl NodeCheckoutBackend for NodeTree {
    fn read(&mut self, _machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        match request {
            NodeRequest::Files { paths, .. } => {
                panic!(
                    "the worktree root's directory test is hub-local, not a node read: {paths:?}"
                )
            }
            NodeRequest::Git { cwd, args, .. } => {
                let toplevel = args.iter().any(|arg| arg == "--show-toplevel");
                let result = if toplevel && self.slow.contains(&cwd) {
                    NodeGitResult {
                        exit_code: None,
                        timed_out: true,
                        stdout: Vec::new(),
                        stderr: String::new(),
                        truncated: false,
                    }
                } else if let Some(top) = self.toplevels.get(&cwd).filter(|_| toplevel) {
                    NodeGitResult {
                        exit_code: Some(0),
                        timed_out: false,
                        stdout: format!("{top}\n").into_bytes(),
                        stderr: String::new(),
                        truncated: false,
                    }
                } else {
                    NodeGitResult {
                        exit_code: Some(128),
                        timed_out: false,
                        stdout: Vec::new(),
                        stderr: "fatal: not a git repository (or any of the parent directories)"
                            .into(),
                        truncated: false,
                    }
                };
                Ok(NodeReply::Git(result))
            }
        }
    }
}

struct Delivery {
    rows: Rows,
    project: PassProject,
    origin: EpochScope,
    node: Option<NodeTree>,
    cwd: Option<String>,
    metadata_path: Option<Value>,
}

impl Delivery {
    fn local(cwd: Option<&Path>) -> Self {
        Self {
            rows: Rows::default(),
            project: PassProject::Project(PROJECT),
            origin: EpochScope::Local,
            node: None,
            cwd: cwd.map(text),
            metadata_path: None,
        }
    }

    fn remote(node: NodeTree, cwd: &str) -> Self {
        Self {
            origin: EpochScope::Remote(NODE),
            node: Some(node),
            cwd: Some(cwd.into()),
            ..Self::local(None)
        }
    }
}

struct Seen {
    path: Option<SeenPath>,
    result: Result<DriverOutcome, DriverError>,
    asked: Vec<(EpochScope, Uuid, Option<String>)>,
}

async fn deliver(delivery: Delivery) -> Seen {
    let probe = Arc::new(Probe::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let lifecycle = RecordPath {
        seen: Arc::clone(&seen),
        note: ObserveNote::standard(Arc::clone(&probe)),
    };
    let rows = Arc::new(delivery.rows);
    let mut driver = subject_with_store(
        Vec::new(),
        probe,
        Arc::new(lifecycle),
        RowStore(Arc::clone(&rows)),
    );
    if let Some(node) = delivery.node {
        driver = driver.with_node_checkout(move || Box::new(node.clone()));
    }
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook: HookEvent = event(SessionSource::Codex);
    hook.cwd = delivery.cwd;
    if let Some(path) = delivery.metadata_path {
        hook.metadata.insert("project_path".into(), path);
    }
    let mut admission = Admission(0);
    let result = driver
        .evaluate(DriverInput {
            project: delivery.project,
            checkout_origin: delivery.origin,
            ..input(&mut hook, Some(SESSION), &classes, &mut admission)
        })
        .await;
    let path = seen.lock().expect("fixture seen").first().cloned();
    let asked = rows.asked.lock().expect("fixture asked").clone();
    Seen {
        path,
        result,
        asked,
    }
}

fn text(path: &Path) -> String {
    path.to_str().expect("fixture path is UTF-8").to_owned()
}

fn git_init(path: &Path) -> PathBuf {
    std::fs::create_dir_all(path).expect("fixture dir");
    let status = Command::new("git")
        .args(["init", "-q"])
        .arg(path)
        .status()
        .expect("run git init");
    assert!(status.success(), "git init {}", path.display());
    path.to_owned()
}

/// What `git rev-parse --show-toplevel` prints for a hub checkout: its real path.
fn toplevel(path: &Path) -> String {
    text(&std::fs::canonicalize(path).expect("fixture realpath"))
}

/// Both the metadata and the pass data carry `path`.
fn resolved(path: &str) -> Option<SeenPath> {
    Some(SeenPath {
        metadata: Some(json!(path)),
        data: Some(json!(path)),
    })
}

fn unresolved() -> Option<SeenPath> {
    Some(SeenPath {
        metadata: None,
        data: None,
    })
}

/// Row 1: a hub cwd inside the primary checkout answers the primary row's own spelling.
#[tokio::test]
async fn hub_cwd_in_the_primary_checkout_resolves_the_primary_row() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    std::fs::create_dir_all(repo.join("sub")).expect("fixture subdir");
    let mut delivery = Delivery::local(Some(&repo.join("sub")));
    delivery.rows.primary.insert("local".into(), text(&repo));
    let seen = deliver(delivery).await;
    assert!(seen.result.is_ok());
    assert_eq!(seen.path, resolved(&text(&repo)));
    // The overlay is asked for only when the worktree is not the primary
    // (hook_project_path.py:102-109).
    assert_eq!(seen.asked, vec![(EpochScope::Local, PROJECT, None)]);
}

/// Row 1b: the hub branch compares resolved paths (hook_project_path.py:102), so a cwd
/// through a link whose real path is the primary's still answers the primary row.
#[cfg(unix)]
#[tokio::test]
async fn hub_primary_comparison_follows_links() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&repo, &link).expect("fixture link");
    let mut delivery = Delivery::local(Some(&link));
    delivery.rows.primary.insert("local".into(), text(&link));
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved(&text(&link)));
    assert_eq!(seen.asked, vec![(EpochScope::Local, PROJECT, None)]);
}

/// Row 2: a worktree registered for the project answers its registered spelling.
#[tokio::test]
async fn hub_registered_overlay_resolves_its_registered_spelling() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    let overlay = git_init(&temp.path().join("overlay"));
    let mut delivery = Delivery::local(Some(&overlay));
    delivery.rows.primary.insert("local".into(), text(&repo));
    delivery
        .rows
        .overlays
        .insert(toplevel(&overlay), "/registered/overlay/spelling".into());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved("/registered/overlay/spelling"));
}

/// Row 3: an unregistered worktree falls back to its own root (OverlayRegistrationRejected).
#[tokio::test]
async fn hub_unregistered_worktree_keeps_the_worktree_root() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    let overlay = git_init(&temp.path().join("overlay"));
    let mut delivery = Delivery::local(Some(&overlay));
    delivery.rows.primary.insert("local".into(), text(&repo));
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved(&toplevel(&overlay)));
}

/// Row 4: without a checkout row the worktree root stands (CheckoutNotFound).
#[tokio::test]
async fn hub_without_a_checkout_row_keeps_the_worktree_root() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    let seen = deliver(Delivery::local(Some(&repo))).await;
    assert_eq!(seen.path, resolved(&toplevel(&repo)));
}

/// Row 5: a checkout-free project reads no row and keeps the worktree root.
#[tokio::test]
async fn checkout_free_project_reads_no_row() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    let mut delivery = Delivery::local(Some(&repo));
    delivery.project = PassProject::Project(CHECKOUT_FREE);
    delivery
        .rows
        .primary
        .insert("local".into(), "/never/read".into());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved(&toplevel(&repo)));
    assert!(seen.asked.is_empty());
}

/// A plain hub directory under `temp`. A node path is a worktree candidate only when it is a
/// directory on the hub too (git_utils.py:388); its `rev-parse` then runs on the node.
fn hub_dir(temp: &Path, name: &str) -> String {
    let path = temp.join(name);
    std::fs::create_dir_all(&path).expect("fixture dir");
    text(&path)
}

/// Rows 6 and 12: a node delivery takes its worktree root from the node's `rev-parse` and
/// compares it with the node machine's row by normpath (hook_project_path.py:75-80).
#[tokio::test]
async fn node_row_matching_by_normpath_resolves_on_the_node() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let cwd = hub_dir(temp.path(), "repo/sub");
    let root = text(&temp.path().join("repo"));
    let row = format!("{}/./repo/", text(temp.path()));
    let node = NodeTree {
        toplevels: HashMap::from([(cwd.clone(), root)]),
        slow: Vec::new(),
    };
    let mut delivery = Delivery::remote(node, &cwd);
    delivery.rows.primary.insert(NODE.to_string(), row.clone());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved(&row));
    assert_eq!(seen.asked, vec![(EpochScope::Remote(NODE), PROJECT, None)]);
}

/// Row 6: a node row that names another checkout leaves the worktree root.
#[tokio::test]
async fn node_row_for_another_checkout_keeps_the_worktree_root() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let cwd = hub_dir(temp.path(), "repo");
    let node = NodeTree {
        toplevels: HashMap::from([(cwd.clone(), "/synthetic/node/repo".into())]),
        slow: Vec::new(),
    };
    let mut delivery = Delivery::remote(node, &cwd);
    delivery
        .rows
        .primary
        .insert(NODE.to_string(), "/synthetic/node/other".into());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved("/synthetic/node/repo"));
}

/// Row 6c: a node cwd that is no directory on the hub gives no worktree root, though the
/// node would answer its `rev-parse`, so the node machine's row stands
/// (hook_project_path.py:76-77).
#[tokio::test]
async fn node_row_stands_without_a_worktree_root() {
    let node = NodeTree {
        toplevels: HashMap::from([(
            "/synthetic/node/plain".into(),
            "/synthetic/node/plain".into(),
        )]),
        slow: Vec::new(),
    };
    let mut delivery = Delivery::remote(node, "/synthetic/node/plain");
    delivery
        .rows
        .primary
        .insert(NODE.to_string(), "/synthetic/node/main".into());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved("/synthetic/node/main"));
}

/// Row 6b: the node branch compares by normpath only, so a row naming a link to the
/// worktree does not match it.
#[cfg(unix)]
#[tokio::test]
async fn node_row_is_not_compared_through_links() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let cwd = hub_dir(temp.path(), "repo");
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&cwd, &alias).expect("fixture link");
    let node = NodeTree {
        toplevels: HashMap::from([(cwd.clone(), cwd.clone())]),
        slow: Vec::new(),
    };
    let mut delivery = Delivery::remote(node, &cwd);
    delivery.rows.primary.insert(NODE.to_string(), text(&alias));
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved(&cwd));
}

/// Row 7: a cwd outside any checkout, no metadata path and no row resolve nothing and write
/// nothing.
#[tokio::test]
async fn cwd_outside_a_checkout_resolves_nothing() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let plain = temp.path().join("plain");
    std::fs::create_dir_all(&plain).expect("fixture dir");
    let seen = deliver(Delivery::local(Some(&plain))).await;
    assert!(seen.result.is_ok());
    assert_eq!(seen.path, unresolved());
}

/// Row 7b: without a worktree root the primary row stands (hook_project_path.py:102-104).
#[tokio::test]
async fn primary_row_stands_without_a_worktree_root() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let plain = temp.path().join("plain");
    std::fs::create_dir_all(&plain).expect("fixture dir");
    let mut delivery = Delivery::local(Some(&plain));
    delivery
        .rows
        .primary
        .insert("local".into(), "/synthetic/primary".into());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved("/synthetic/primary"));
    assert_eq!(seen.asked, vec![(EpochScope::Local, PROJECT, None)]);
}

/// Row 8: a blank cwd is skipped (git_utils.py:384-387) and the metadata path is the
/// candidate.
#[tokio::test]
async fn metadata_path_is_the_candidate_after_a_blank_cwd() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    std::fs::create_dir_all(repo.join("sub")).expect("fixture subdir");
    let mut delivery = Delivery::local(None);
    delivery.cwd = Some("   ".into());
    delivery.metadata_path = Some(json!(text(&repo.join("sub"))));
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved(&toplevel(&repo)));
}

/// Row 8: only a string metadata path is a candidate (hooks.py:491-494).
#[tokio::test]
async fn non_string_metadata_path_is_ignored() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let plain = temp.path().join("plain");
    std::fs::create_dir_all(&plain).expect("fixture dir");
    let mut delivery = Delivery::local(Some(&plain));
    delivery.metadata_path = Some(json!(5));
    let seen = deliver(delivery).await;
    assert_eq!(
        seen.path,
        Some(SeenPath {
            metadata: Some(json!(5)),
            data: None,
        })
    );
}

/// Row 8: a git timeout on the cwd skips it, and the metadata candidate still resolves
/// (git_utils.py:407-413).
#[tokio::test]
async fn git_timeout_on_the_cwd_falls_through_to_the_metadata_path() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let slow = hub_dir(temp.path(), "slow");
    let sub = hub_dir(temp.path(), "repo/sub");
    let node = NodeTree {
        toplevels: HashMap::from([(sub.clone(), "/synthetic/node/repo".into())]),
        slow: vec![slow.clone()],
    };
    let mut delivery = Delivery::remote(node, &slow);
    delivery.metadata_path = Some(json!(sub));
    let seen = deliver(delivery).await;
    assert!(seen.result.is_ok());
    assert_eq!(seen.path, resolved("/synthetic/node/repo"));
}

/// Row 10: with no project bound the worktree root is still resolved and written
/// (hook_project_path.py:62-71), and no row is read.
#[tokio::test]
async fn unbound_project_still_resolves_the_worktree_root() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    let mut delivery = Delivery::local(Some(&repo));
    delivery.project = PassProject::GlobalOnly;
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved(&toplevel(&repo)));
    assert!(seen.asked.is_empty());
}

/// Row 11: a database error is outside Python's soft set (hook_project_path.py:86-92) and
/// escapes `_evaluate_rules` (hooks.py:866-868), so the pass fails instead of falling back.
#[tokio::test]
async fn checkout_row_store_error_fails_the_pass() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let repo = git_init(&temp.path().join("repo"));
    let mut delivery = Delivery::local(Some(&repo));
    delivery.rows.error = Some(DriverError::SeamUnavailable);
    let seen = deliver(delivery).await;
    assert_eq!(seen.result.err(), Some(DriverError::SeamUnavailable));
    assert_eq!(seen.path, None);
}

fn toplevel_read(request: &NodeRequest) -> bool {
    matches!(request, NodeRequest::Git { args, .. } if args.iter().any(|arg| arg == "--show-toplevel"))
}

/// A node that counts the worktree-root reads it answers.
#[derive(Clone)]
struct CountingNode {
    tree: NodeTree,
    toplevel_reads: Arc<AtomicUsize>,
}

impl NodeCheckoutBackend for CountingNode {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        if toplevel_read(&request) {
            self.toplevel_reads.fetch_add(1, Ordering::SeqCst);
        }
        self.tree.read(machine, request)
    }
}

/// A node whose worktree-root read waits, up to a bound, for a signal that only another task
/// on the test's single-threaded runtime sends. Unsignaled, the read times out.
#[derive(Clone)]
struct GatedNode {
    tree: NodeTree,
    started: Arc<AtomicBool>,
    gate: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl NodeCheckoutBackend for GatedNode {
    fn read(&mut self, machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        if toplevel_read(&request) {
            self.started.store(true, Ordering::SeqCst);
            let signaled = self
                .gate
                .lock()
                .expect("fixture gate")
                .recv_timeout(Duration::from_secs(2));
            if signaled.is_err() {
                return Ok(NodeReply::Git(NodeGitResult {
                    exit_code: None,
                    timed_out: true,
                    stdout: Vec::new(),
                    stderr: String::new(),
                    truncated: false,
                }));
            }
        }
        self.tree.read(machine, request)
    }
}

/// Node deliveries from each cwd in turn through one driver, with no checkout row, so each
/// worktree root stands. Returns the project path each delivery saw.
async fn deliver_through_one_driver<N>(node: N, cwds: &[&str]) -> Vec<Option<SeenPath>>
where
    N: NodeCheckoutBackend + Clone + Send + Sync + 'static,
{
    let probe = Arc::new(Probe::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let lifecycle = RecordPath {
        seen: Arc::clone(&seen),
        note: ObserveNote::standard(Arc::clone(&probe)),
    };
    let driver = subject_with_store(
        Vec::new(),
        probe,
        Arc::new(lifecycle),
        RowStore(Arc::new(Rows::default())),
    )
    .with_node_checkout(move || Box::new(node.clone()));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    for cwd in cwds {
        let mut hook: HookEvent = event(SessionSource::Codex);
        hook.cwd = Some((*cwd).to_owned());
        let mut admission = Admission(0);
        let result = driver
            .evaluate(DriverInput {
                project: PassProject::Project(PROJECT),
                checkout_origin: EpochScope::Remote(NODE),
                ..input(&mut hook, Some(SESSION), &classes, &mut admission)
            })
            .await;
        assert_eq!(result.err(), None, "delivery from {cwd}");
    }
    let seen = seen.lock().expect("fixture seen");
    seen.iter().cloned().map(Some).collect()
}

/// Row 13 (git_utils.py:366-370, :391-393 and :415-418, ruling A1): a candidate's worktree
/// root is read once and then answered from the driver's cache, keyed by the delivering
/// machine and the stripped path.
#[tokio::test]
async fn repeated_candidate_reads_its_worktree_root_once() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let cwd = hub_dir(temp.path(), "repo/sub");
    let reads = Arc::new(AtomicUsize::new(0));
    let node = CountingNode {
        tree: NodeTree {
            toplevels: HashMap::from([(cwd.clone(), "/synthetic/node/repo".into())]),
            slow: Vec::new(),
        },
        toplevel_reads: Arc::clone(&reads),
    };
    let padded = format!("  {cwd}\n");
    let seen = deliver_through_one_driver(node, &[&cwd, &padded]).await;
    assert_eq!(seen, vec![resolved("/synthetic/node/repo"); 2]);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

/// Row 13: a candidate outside any worktree is not cached (git_utils.py:369), so each
/// delivery reads it again.
#[tokio::test]
async fn candidate_outside_a_worktree_is_read_again() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let cwd = hub_dir(temp.path(), "plain");
    let reads = Arc::new(AtomicUsize::new(0));
    let node = CountingNode {
        tree: NodeTree::default(),
        toplevel_reads: Arc::clone(&reads),
    };
    let seen = deliver_through_one_driver(node, &[&cwd, &cwd]).await;
    assert_eq!(seen, vec![unresolved(); 2]);
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

/// Row 14 (ruling A1): the worktree-root read runs off the async worker, so another task on a
/// single-threaded runtime runs while the read waits.
#[tokio::test]
async fn worktree_root_read_leaves_the_async_worker_free() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let cwd = hub_dir(temp.path(), "repo");
    let started = Arc::new(AtomicBool::new(false));
    let (signal, gate) = mpsc::channel();
    let node = GatedNode {
        tree: NodeTree {
            toplevels: HashMap::from([(cwd.clone(), "/synthetic/node/repo".into())]),
            slow: Vec::new(),
        },
        started: Arc::clone(&started),
        gate: Arc::new(Mutex::new(gate)),
    };
    let sibling = async {
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while !started.load(Ordering::SeqCst) && std::time::Instant::now() < until {
            tokio::task::yield_now().await;
        }
        let _ = signal.send(());
    };
    let cwds = [cwd.as_str()];
    let (seen, ()) = tokio::join!(deliver_through_one_driver(node, &cwds), sibling);
    assert_eq!(seen, vec![resolved("/synthetic/node/repo")]);
}

/// A node whose every read times out, counting the reads it is asked.
#[derive(Clone)]
struct TimedOutNode(Arc<AtomicUsize>);

impl NodeCheckoutBackend for TimedOutNode {
    fn read(&mut self, _machine: Uuid, _request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(NodeReadError::TimedOut)
    }
}

/// A transport failure on the worktree-root read latches the delivery
/// (checkout_reads.py:256-308): the event's later node reads refuse without asking the node.
#[tokio::test]
async fn failed_worktree_root_read_latches_the_delivery() {
    let temp = tempfile::tempdir().expect("fixture temp");
    let cwd = hub_dir(temp.path(), "repo");
    let reads = Arc::new(AtomicUsize::new(0));
    let node = TimedOutNode(Arc::clone(&reads));
    let probe = Arc::new(Probe::default());
    let driver = subject_with_store(
        Vec::new(),
        Arc::clone(&probe),
        Arc::new(ObserveNote::standard(probe)),
        RowStore(Arc::new(Rows::default())),
    )
    .with_node_checkout(move || Box::new(node.clone()));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook: HookEvent = event(SessionSource::Claude);
    hook.event_type = HookEventType::BeforeTool;
    hook.cwd = Some(cwd);
    hook.data = Map::from_iter([
        ("tool_name".to_owned(), json!("Bash")),
        (
            "tool_input".to_owned(),
            json!({"command": "git -C /synthetic/node/checkout merge --ff-only fixture"}),
        ),
    ]);
    let mut admission = Admission(0);
    let result = driver
        .evaluate(DriverInput {
            project: PassProject::Project(PROJECT),
            checkout_origin: EpochScope::Remote(NODE),
            ..input(&mut hook, Some(SESSION), &classes, &mut admission)
        })
        .await;
    assert_eq!(result.err(), Some(DriverError::InputUnavailable));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}
