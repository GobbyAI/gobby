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
use std::sync::{Arc, Mutex};

use driver_cases::*;
use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, PassProject, RuleDriver,
};
use gobby_workflows::engine::native_driver::CheckoutRoots;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, SessionSource};
use gobby_workflows::seams::{
    CheckoutFacts, NodeCheckoutBackend, NodeGitResult, NodeReadError, NodeReply, NodeRequest,
    PathFact, PathKind,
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

/// A node that knows which of its paths are directories and where each git worktree tops out.
#[derive(Clone, Default)]
struct NodeTree {
    dirs: Vec<String>,
    toplevels: HashMap<String, String>,
    /// Directories whose `rev-parse` times out.
    slow: Vec<String>,
}

impl NodeCheckoutBackend for NodeTree {
    fn read(&mut self, _machine: Uuid, request: NodeRequest) -> Result<NodeReply, NodeReadError> {
        match request {
            NodeRequest::Files { paths, .. } => Ok(NodeReply::Files(CheckoutFacts {
                root: "/synthetic/node".into(),
                project_id: PROJECT.to_string(),
                home: "/synthetic/node/home".into(),
                temp_dir: "/synthetic/node/tmp".into(),
                files: paths
                    .into_iter()
                    .map(|path| PathFact {
                        kind: if self.dirs.contains(&path) {
                            PathKind::Dir
                        } else {
                            PathKind::Missing
                        },
                        resolved: path.clone(),
                        path,
                        checkout_root: None,
                        git_common_dir: None,
                        project_root: None,
                        project_id: None,
                        data: None,
                        truncated: false,
                    })
                    .collect(),
            })),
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
    assert_eq!(
        seen.asked,
        vec![(EpochScope::Local, PROJECT, Some(toplevel(&repo)))]
    );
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

/// Rows 6 and 12: a node delivery resolves on the node, through the node machine's row,
/// though none of its paths exists on the hub. The row matches by normpath
/// (hook_project_path.py:75-80).
#[tokio::test]
async fn node_row_matching_by_normpath_resolves_on_the_node() {
    let node = NodeTree {
        dirs: vec!["/synthetic/node/repo/sub".into()],
        toplevels: HashMap::from([(
            "/synthetic/node/repo/sub".into(),
            "/synthetic/node/repo".into(),
        )]),
        slow: Vec::new(),
    };
    let mut delivery = Delivery::remote(node, "/synthetic/node/repo/sub");
    delivery
        .rows
        .primary
        .insert(NODE.to_string(), "/synthetic/node/./repo/".into());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved("/synthetic/node/./repo/"));
    assert_eq!(seen.asked, vec![(EpochScope::Remote(NODE), PROJECT, None)]);
}

/// Row 6: a node row that names another checkout leaves the worktree root.
#[tokio::test]
async fn node_row_for_another_checkout_keeps_the_worktree_root() {
    let node = NodeTree {
        dirs: vec!["/synthetic/node/repo".into()],
        toplevels: HashMap::from([("/synthetic/node/repo".into(), "/synthetic/node/repo".into())]),
        slow: Vec::new(),
    };
    let mut delivery = Delivery::remote(node, "/synthetic/node/repo");
    delivery
        .rows
        .primary
        .insert(NODE.to_string(), "/synthetic/node/other".into());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved("/synthetic/node/repo"));
}

/// Row 6c: on a node with no worktree root, the node machine's row stands
/// (hook_project_path.py:76-77).
#[tokio::test]
async fn node_row_stands_without_a_worktree_root() {
    let node = NodeTree {
        dirs: vec!["/synthetic/node/plain".into()],
        ..NodeTree::default()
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
#[tokio::test]
async fn node_row_is_not_compared_through_links() {
    let node = NodeTree {
        dirs: vec![
            "/synthetic/node/repo".into(),
            "/synthetic/node/alias".into(),
        ],
        toplevels: HashMap::from([
            ("/synthetic/node/repo".into(), "/synthetic/node/repo".into()),
            (
                "/synthetic/node/alias".into(),
                "/synthetic/node/repo".into(),
            ),
        ]),
        slow: Vec::new(),
    };
    let mut delivery = Delivery::remote(node, "/synthetic/node/repo");
    delivery
        .rows
        .primary
        .insert(NODE.to_string(), "/synthetic/node/alias".into());
    let seen = deliver(delivery).await;
    assert_eq!(seen.path, resolved("/synthetic/node/repo"));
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
    let node = NodeTree {
        dirs: vec![
            "/synthetic/node/slow".into(),
            "/synthetic/node/repo/sub".into(),
        ],
        toplevels: HashMap::from([(
            "/synthetic/node/repo/sub".into(),
            "/synthetic/node/repo".into(),
        )]),
        slow: vec!["/synthetic/node/slow".into()],
    };
    let mut delivery = Delivery::remote(node, "/synthetic/node/slow");
    delivery.metadata_path = Some(json!("/synthetic/node/repo/sub"));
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
