//! The events that leave a graph version unreferenced, driven through the real index and sync
//! paths against the PostgreSQL test hub and the isolated graph store. Each overlay event
//! (a deleted file, a file that matches its parent again, an edit, a deselected path handed to a
//! sync) deletes the versions it unreferences from the overlay's graph namespace. A registry
//! project's edits and deletions delete nothing: content GC owns those versions. A removed pin's
//! copy that an event leaves behind (a busy path, a failed retirement) is invisible to reads,
//! which select by hash, and stays through repair under the overlay's claim, since a live overlay
//! gets no periodic backstop: the clear of the overlay's namespace removes it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::{
    KEPT, PATH, ProjectCleanup, git, graph_hashes, live_graph, mark_projected, path_node_count,
    project_version, set, sync_flags, whole_tree_sync_request,
};
use crate::commands::index::{RunIndexLockedOutput, run_index_locked};
use crate::commands::{graph, pin, repair};
use crate::config::{Context, FalkorConfig, ProjectIndexScope};
use crate::db;
use crate::freshness::{self, FreshnessScope, FreshnessStatus};
use crate::index::indexer::IndexRequest;
use crate::index::{api, hasher};
use crate::index_lock::{self, IndexLockPolicy};
use crate::output::Format;
use crate::projection::sync::{SilentProjectionProgress, sync_after_index};
use crate::visibility::grant_fixture::{MaintenancePrincipal, RegisteredWorktree, path_overlay_id};
use crate::visibility::pin_fixture::PinFixture;
use gobby_core::falkor::GraphClient;

/// The registry project's own file, kept apart from `PATH` so the overlay never inherits it.
const REGISTRY_PATH: &str = "registry_retired.rs";

/// A second untracked overlay file, so one refresh can be shown to leave another path alone.
const OTHER_PATH: &str = "other_retired.rs";

const FIRST: &[u8] = b"pub fn first_version() -> u8 { 1 }\n";
const SECOND: &[u8] = b"pub fn second_version() -> u8 { 2 }\n";

/// A git repository registered as a registry project and a worktree of it indexed as its
/// overlay, each with a context on the test graph.
struct Worktree {
    base: tempfile::TempDir,
    parent_root: PathBuf,
    overlay_root: PathBuf,
    parent: Context,
    overlay: Context,
    _cleanup: [ProjectCleanup; 2],
}

impl Worktree {
    fn new(config: FalkorConfig) -> anyhow::Result<Self> {
        Self::build(config, |_| uuid::Uuid::new_v4().to_string())
    }

    /// A worktree whose overlay id is derived from its path, as production derives it, so a
    /// maintenance binding issued for the parent can claim the overlay once it is registered.
    fn claimable(config: FalkorConfig) -> anyhow::Result<Self> {
        Self::build(config, |overlay_root| {
            path_overlay_id(&overlay_root.to_string_lossy())
        })
    }

    fn build(config: FalkorConfig, overlay_id: fn(&Path) -> String) -> anyhow::Result<Self> {
        let database_url = crate::test_env::postgres_test_database_url("path retirement tests");
        let mut conn = db::connect_readwrite(&database_url)?;
        let base = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let hooks = base.path().join("hooks");
        let parent_root = base.path().join("parent");
        let overlay_root = base.path().join("overlay");
        std::fs::create_dir_all(&hooks)?;
        std::fs::create_dir_all(&parent_root)?;
        std::fs::write(parent_root.join(KEPT), b"pub fn kept() -> u8 { 0 }\n")?;
        git(&parent_root, &hooks, &["init", "-q"])?;
        git(&parent_root, &hooks, &["add", "."])?;
        git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"])?;
        let overlay_arg = overlay_root.to_string_lossy().into_owned();
        git(
            &parent_root,
            &hooks,
            &["worktree", "add", "-q", "-b", "wt", &overlay_arg],
        )?;

        let parent_id = uuid::Uuid::new_v4().to_string();
        let overlay_id = overlay_id(&overlay_root);
        let cleanup = [
            ProjectCleanup {
                database_url: database_url.clone(),
                project_id: parent_id.clone(),
            },
            ProjectCleanup {
                database_url: database_url.clone(),
                project_id: overlay_id.clone(),
            },
        ];
        crate::test_env::seed_test_checkout(&mut conn, &parent_id, &parent_root)
            .map_err(anyhow::Error::msg)?;
        let parent = Context {
            database_url,
            project_root: parent_root.clone(),
            project_id: parent_id.clone(),
            quiet: true,
            falkordb: Some(config),
            qdrant: None,
            embedding: None,
            code_vectors: crate::config::CodeVectorSettings::default(),
            machine_id: gobby_core::machine::read_local_machine_id()?,
            runtime_config_capture_degraded: false,
            index_lease: None,
            indexing: gobby_core::config::IndexingConfig::default(),
            daemon_url: None,
            grant_ai: None,
            index_scope: ProjectIndexScope::Single,
        };
        let overlay = Context {
            project_root: overlay_root.clone(),
            project_id: overlay_id.clone(),
            index_scope: ProjectIndexScope::Overlay {
                overlay_project_id: overlay_id,
                overlay_root: overlay_root.clone(),
                parent_project_id: parent_id,
                parent_root: parent_root.clone(),
            },
            ..parent.clone()
        };
        Ok(Self {
            base,
            parent_root,
            overlay_root,
            parent,
            overlay,
            _cleanup: cleanup,
        })
    }

    fn conn(&self) -> anyhow::Result<postgres::Client> {
        db::connect_readwrite(&self.parent.database_url)
    }

    /// Commits the parent checkout's staged and unstaged changes to tracked and new files, and
    /// returns the new commit.
    fn commit_parent(&self, message: &str) -> anyhow::Result<String> {
        let hooks = self.hooks();
        git(&self.parent_root, &hooks, &["add", "--all", "."])?;
        git(&self.parent_root, &hooks, &["commit", "-q", "-m", message])?;
        self.parent_head()
    }

    /// The parent checkout's current commit.
    fn parent_head(&self) -> anyhow::Result<String> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.parent_root)
            .args(["rev-parse", "HEAD"])
            .output()?;
        anyhow::ensure!(output.status.success(), "git rev-parse HEAD failed");
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    /// Fast-forwards the overlay worktree to `commit`, as a rebase onto the parent leaves it.
    fn fast_forward_overlay(&self, commit: &str) -> anyhow::Result<()> {
        git(
            &self.overlay_root,
            &self.hooks(),
            &["merge", "-q", "--ff-only", commit],
        )
    }

    fn hooks(&self) -> PathBuf {
        self.base.path().join("hooks")
    }

    /// Writes the overlay's isolation marker naming the parent checkout as its pin source at
    /// `base_commit`, as worktree creation records it.
    fn write_pin_marker(&self, base_commit: &str) -> anyhow::Result<()> {
        let dir = self.overlay_root.join(".gobby");
        std::fs::create_dir_all(&dir)?;
        let marker = serde_json::json!({
            "parent_project_path": self.parent_root.to_string_lossy(),
            "parent_project_id": self.parent.project_id,
            "base_commit": base_commit,
            "ancestor_checkout_path": self.parent_root.to_string_lossy(),
            "ancestor_checkout_identity": self.parent.project_id,
        });
        std::fs::write(dir.join("isolation.json"), marker.to_string())?;
        Ok(())
    }

    /// The overlay's pin rows on this machine, as path to pinned content hash.
    fn pins(&self, conn: &mut postgres::Client) -> anyhow::Result<BTreeMap<String, String>> {
        Ok(conn
            .query(
                "SELECT file_path, content_hash FROM code_overlay_pins
                 WHERE machine_id = $1 AND overlay_project_id = $2",
                &[
                    &db::id_param(&self.overlay.machine_id)?,
                    &db::id_param(&self.overlay.project_id)?,
                ],
            )?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    }

    /// Projects the overlay's pinned copy of `path` with `gcode graph sync-file`, the per-file
    /// sync the daemon runs for a pending pin.
    fn sync_pinned_copy(&self, path: &str) -> anyhow::Result<()> {
        crate::commands::graph::sync_file(&self.overlay, path, false, Format::Json)
    }
}

/// One whole-tree index run of `ctx` that syncs its projections, as maintenance runs it. A graph
/// sync that reports an error fails the test, so an assertion never reads a half-synced graph.
fn index_and_sync(ctx: &Context) -> anyhow::Result<()> {
    match run_index_locked(ctx, whole_tree_sync_request(&ctx.project_root))? {
        RunIndexLockedOutput::Projections(output) => {
            let graph = output.projections.graph;
            anyhow::ensure!(
                graph.error.is_none(),
                "the graph sync reported an error: {graph:?}"
            );
            Ok(())
        }
        RunIndexLockedOutput::IndexOnly(_) => {
            anyhow::bail!("a run that syncs projections returned no projection report")
        }
    }
}

/// Writes `contents` to `rel` under `root`, then runs `index_and_sync`.
fn write_and_sync(ctx: &Context, root: &Path, rel: &str, contents: &[u8]) -> anyhow::Result<()> {
    std::fs::write(root.join(rel), contents)?;
    index_and_sync(ctx)
}

/// A read's freshness refresh that deselects a deleted overlay file deletes the file's versions
/// from the overlay's namespace, in an explicit-file refresh and in a whole-project refresh
/// alike: no later index run sees a path whose selector is gone.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn freshness_refresh_retires_deleted_overlay_file_versions() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_freshness")? else {
        return Ok(());
    };
    let tree = Worktree::new(config)?;
    let mut conn = tree.conn()?;
    let first_hash = hasher::content_hash(FIRST);
    let second_hash = hasher::content_hash(SECOND);

    let overlay = &tree.overlay.project_id;
    std::fs::write(tree.overlay_root.join(PATH), FIRST)?;
    write_and_sync(&tree.overlay, &tree.overlay_root, OTHER_PATH, SECOND)?;
    assert!(
        graph_hashes(&mut live.0, overlay, PATH)?.contains(&first_hash)
            && graph_hashes(&mut live.0, overlay, OTHER_PATH)?.contains(&second_hash),
        "both overlay files are projected before they are deleted"
    );
    std::fs::remove_file(tree.overlay_root.join(PATH))?;
    std::fs::remove_file(tree.overlay_root.join(OTHER_PATH))?;

    let status = freshness::ensure_fresh(
        &tree.overlay,
        FreshnessScope::Files(vec![PathBuf::from(PATH)]),
    )?;
    assert_eq!(status, FreshnessStatus::Checked, "the file refresh ran");
    assert_eq!(
        path_node_count(&mut live.0, overlay, PATH)?,
        0,
        "the explicit-file refresh that deselects the deleted file leaves no node of it"
    );
    assert_eq!(
        sync_flags(&mut conn, overlay, PATH, &first_hash)?,
        (false, true),
        "the version the file refresh retired no longer claims a graph copy"
    );
    assert!(
        graph_hashes(&mut live.0, overlay, OTHER_PATH)?.contains(&second_hash),
        "the file refresh leaves the paths it did not refresh alone"
    );

    let status = freshness::ensure_fresh(&tree.overlay, FreshnessScope::Project)?;
    assert_eq!(status, FreshnessStatus::Checked, "the project refresh ran");
    assert_eq!(
        path_node_count(&mut live.0, overlay, OTHER_PATH)?,
        0,
        "the whole-project refresh that deselects the deleted file leaves no node of it"
    );
    assert_eq!(
        sync_flags(&mut conn, overlay, OTHER_PATH, &second_hash)?,
        (false, true),
        "the version the project refresh retired no longer claims a graph copy"
    );
    Ok(())
}

/// The number of this overlay's selectors of `path`, on any machine.
fn selector_count(conn: &mut postgres::Client, project: &str, path: &str) -> anyhow::Result<i64> {
    Ok(conn
        .query_one(
            "SELECT count(*) FROM code_indexed_file_states
             WHERE project_id = $1 AND file_path = $2",
            &[&db::id_param(project)?, &path],
        )?
        .get(0))
}

/// A retirement that fails inside a read's freshness refresh degrades the read and never drops
/// it: the read is answered with a degraded status naming the retirement, the refresh's index
/// pass still deselects the deleted file, and the versions the failed retirement could not reach
/// stay in the graph still claimed, in an explicit-file and a whole-project read alike.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn freshness_refresh_degrades_on_a_retire_failure() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_freshness_degraded")? else {
        return Ok(());
    };
    let tree = Worktree::new(config.clone())?;
    let mut conn = tree.conn()?;
    let first_hash = hasher::content_hash(FIRST);
    let second_hash = hasher::content_hash(SECOND);

    let overlay = &tree.overlay.project_id;
    std::fs::write(tree.overlay_root.join(PATH), FIRST)?;
    write_and_sync(&tree.overlay, &tree.overlay_root, OTHER_PATH, SECOND)?;
    assert!(
        graph_hashes(&mut live.0, overlay, PATH)?.contains(&first_hash)
            && graph_hashes(&mut live.0, overlay, OTHER_PATH)?.contains(&second_hash),
        "both overlay files are projected before they are deleted"
    );
    std::fs::remove_file(tree.overlay_root.join(PATH))?;
    std::fs::remove_file(tree.overlay_root.join(OTHER_PATH))?;
    // The same overlay with a graph store that refuses its credentials: the refresh's index pass
    // touches only the hub, so the retirement is the first step that fails.
    let refused = Context {
        falkordb: Some(FalkorConfig {
            password: Some("not-the-store-password".to_string()),
            ..config
        }),
        ..tree.overlay.clone()
    };

    let status =
        freshness::ensure_fresh(&refused, FreshnessScope::Files(vec![PathBuf::from(PATH)]))?;
    let FreshnessStatus::Degraded(detail) = status else {
        panic!("a failed retirement degrades the explicit-file read, got {status:?}");
    };
    assert!(
        detail.starts_with("retire the graph versions of"),
        "the explicit-file read's degraded detail names the retirement: {detail}"
    );
    assert_eq!(
        selector_count(&mut conn, overlay, PATH)?,
        0,
        "the explicit-file refresh still deselected the deleted file"
    );
    assert!(
        graph_hashes(&mut live.0, overlay, PATH)?.contains(&first_hash)
            && sync_flags(&mut conn, overlay, PATH, &first_hash)?.0,
        "the failed retirement left the version in the graph and still claimed"
    );

    let read = freshness::ensure_read_fresh(&refused, FreshnessScope::ProjectRead)?;
    let FreshnessStatus::Degraded(detail) = &read.status else {
        panic!(
            "a failed retirement degrades the whole-project read, got {:?}",
            read.status
        );
    };
    assert!(
        detail.starts_with("retire the graph versions of"),
        "the whole-project read's degraded detail names the retirement: {detail}"
    );
    assert!(
        read.stale
            .as_ref()
            .is_some_and(|stale| stale.iter().any(|path| path == OTHER_PATH)),
        "the degraded whole-project read keeps the deleted file in its stale set: {:?}",
        read.stale
    );
    assert_eq!(
        selector_count(&mut conn, overlay, OTHER_PATH)?,
        0,
        "the whole-project refresh still deselected the deleted file"
    );
    assert!(
        graph_hashes(&mut live.0, overlay, OTHER_PATH)?.contains(&second_hash)
            && sync_flags(&mut conn, overlay, OTHER_PATH, &second_hash)?.0,
        "the failed retirement left the version in the graph and still claimed"
    );
    Ok(())
}

/// An index run whose retirement of a deselected overlay file fails before it reaches any path
/// (the graph store refuses the credentials, so no graph session opens) records the cleanup
/// degradation without a path, and the run's JSON omits the `file_path` key for it rather than
/// printing an empty path. The index pass still deselects the file.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn index_run_cleanup_degradation_omits_the_path_it_never_reached() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_pathless_degradation")? else {
        return Ok(());
    };
    let tree = Worktree::new(config.clone())?;
    let mut conn = tree.conn()?;
    let first_hash = hasher::content_hash(FIRST);
    let overlay = &tree.overlay.project_id;
    write_and_sync(&tree.overlay, &tree.overlay_root, PATH, FIRST)?;
    assert!(
        graph_hashes(&mut live.0, overlay, PATH)?.contains(&first_hash),
        "the overlay file is projected before it is deleted"
    );
    std::fs::remove_file(tree.overlay_root.join(PATH))?;
    let refused = Context {
        falkordb: Some(FalkorConfig {
            password: Some("not-the-store-password".to_string()),
            ..config
        }),
        ..tree.overlay.clone()
    };

    let request = IndexRequest {
        sync_projections: false,
        ..whole_tree_sync_request(&tree.overlay_root)
    };
    let RunIndexLockedOutput::IndexOnly(outcome) = run_index_locked(&refused, request)? else {
        panic!("a run that does not sync projections returns the index outcome alone");
    };

    assert_eq!(
        selector_count(&mut conn, overlay, PATH)?,
        0,
        "the index pass still deselected the deleted file"
    );
    let json = serde_json::to_value(&outcome)?;
    let cleanup: Vec<&serde_json::Value> = json["degraded"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["kind"] == "projection_cleanup_failed")
        .collect();
    let [entry] = cleanup.as_slice() else {
        panic!("the failed retirement records one cleanup degradation: {json}");
    };
    let keys: std::collections::BTreeSet<&str> = entry
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        std::collections::BTreeSet::from(["kind", "message", "target"]),
        "the degradation of a failure that reached no path carries no file_path key: {entry}"
    );
    assert_eq!(
        entry["target"], "graph",
        "the degradation names the graph as the cleanup's target: {entry}"
    );
    Ok(())
}

/// A registry project's edit and deletion leave every version in its namespace. An overlay file
/// deleted from the worktree has its versions deleted from the overlay's namespace by the index
/// run that deselects it, and their rows no longer claim a graph copy.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn full_index_checks_the_hold_before_retiring_deselected_paths() -> anyhow::Result<()> {
    use crate::commands::index::run_index_locked_with_hold;
    use crate::graph::code_graph::hold_observer::with_ensure_failure_after;
    use crate::graph::code_graph::{SnapshotHold, SnapshotHoldFailure};

    let (config, mut live) = live_graph("gcode_retire_hold")?
        .expect("isolated FalkorDB is required to check the retirement gate");
    let tree = Worktree::new(config)?;
    let overlay = &tree.overlay.project_id;
    write_and_sync(&tree.overlay, &tree.overlay_root, PATH, FIRST)?;
    std::fs::remove_file(tree.overlay_root.join(PATH))?;
    let mut request = whole_tree_sync_request(&tree.overlay_root);
    request.full = true;

    let result = with_ensure_failure_after(1, || {
        let hold = SnapshotHold::acquire(&tree.overlay, None)?;
        run_index_locked_with_hold(&tree.overlay, request, Some(hold))
    });

    assert_eq!(
        graph_hashes(&mut live.0, overlay, PATH)?,
        set(&[&hasher::content_hash(FIRST)]),
        "the hold must be checked before retiring a deselected path"
    );
    assert!(
        result.is_err_and(|error| error.is::<SnapshotHoldFailure>()),
        "index must report the failed retirement hold"
    );
    Ok(())
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn full_index_stops_before_retiring_the_next_path_when_the_hold_fails() -> anyhow::Result<()> {
    use crate::commands::index::run_index_locked_with_hold;
    use crate::graph::code_graph::hold_observer::with_ensure_failure_after;
    use crate::graph::code_graph::{SnapshotHold, SnapshotHoldFailure};

    let (config, mut live) = live_graph("gcode_retire_per_path_hold")?
        .expect("isolated FalkorDB is required to check the retirement gate");
    let tree = Worktree::new(config)?;
    let overlay = &tree.overlay.project_id;
    let paths = [(PATH, FIRST), (OTHER_PATH, SECOND)];
    for (path, code) in paths {
        write_and_sync(&tree.overlay, &tree.overlay_root, path, code)?;
    }
    for (path, code) in paths {
        assert!(graph_hashes(&mut live.0, overlay, path)?.contains(&hasher::content_hash(code)));
        std::fs::remove_file(tree.overlay_root.join(path))?;
    }
    let mut request = whole_tree_sync_request(&tree.overlay_root);
    request.full = true;

    // Allow the index pass, the retirement phase, and the first path to pass their checks.
    let result = with_ensure_failure_after(3, || {
        let hold = SnapshotHold::acquire(&tree.overlay, None)?;
        run_index_locked_with_hold(&tree.overlay, request, Some(hold))
    });

    let mut remaining = 0;
    for (path, code) in paths {
        remaining += usize::from(
            graph_hashes(&mut live.0, overlay, path)?.contains(&hasher::content_hash(code)),
        );
    }
    assert_eq!(
        remaining, 1,
        "only the first deselected path may be retired"
    );
    assert!(
        result.is_err_and(|error| error.is::<SnapshotHoldFailure>()),
        "full index must report the failed per-path hold"
    );
    Ok(())
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn index_run_retires_deleted_file_version() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_delete")? else {
        return Ok(());
    };
    let tree = Worktree::new(config)?;
    let mut conn = tree.conn()?;
    let first_hash = hasher::content_hash(FIRST);
    let second_hash = hasher::content_hash(SECOND);

    let registry = &tree.parent.project_id;
    write_and_sync(&tree.parent, &tree.parent_root, REGISTRY_PATH, FIRST)?;
    write_and_sync(&tree.parent, &tree.parent_root, REGISTRY_PATH, SECOND)?;
    assert_eq!(
        graph_hashes(&mut live.0, registry, REGISTRY_PATH)?,
        set(&[&first_hash, &second_hash]),
        "a registry edit leaves the previous version in the registry namespace"
    );
    std::fs::remove_file(tree.parent_root.join(REGISTRY_PATH))?;
    index_and_sync(&tree.parent)?;
    assert_eq!(
        graph_hashes(&mut live.0, registry, REGISTRY_PATH)?,
        set(&[&first_hash, &second_hash]),
        "a registry deletion leaves every version in the registry namespace"
    );

    let overlay = &tree.overlay.project_id;
    write_and_sync(&tree.overlay, &tree.overlay_root, PATH, FIRST)?;
    write_and_sync(&tree.overlay, &tree.overlay_root, PATH, SECOND)?;
    assert!(
        graph_hashes(&mut live.0, overlay, PATH)?.contains(&second_hash),
        "the overlay's current version is projected before the file is deleted"
    );
    std::fs::remove_file(tree.overlay_root.join(PATH))?;
    index_and_sync(&tree.overlay)?;

    assert_eq!(
        path_node_count(&mut live.0, overlay, PATH)?,
        0,
        "the index run that deselects the deleted overlay file leaves no node of it in the graph"
    );
    for hash in [&first_hash, &second_hash] {
        assert_eq!(
            sync_flags(&mut conn, overlay, PATH, hash)?,
            (false, true),
            "retired overlay version {hash} no longer claims a graph copy"
        );
    }
    Ok(())
}

/// An overlay file restored to its parent's content is inherited again: the index run that drops
/// the overlay's selector deletes the overlay's own version of it from the overlay's namespace.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn overlay_inherit_retires_overlay_version() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_inherit")? else {
        return Ok(());
    };
    let tree = Worktree::new(config)?;
    let mut conn = tree.conn()?;
    index_and_sync(&tree.parent)?;
    let parent_bytes = std::fs::read(tree.parent_root.join(KEPT))?;
    let diverged = b"pub fn kept() -> u8 { 41 }\n";
    let diverged_hash = hasher::content_hash(diverged);

    let overlay = &tree.overlay.project_id;
    write_and_sync(&tree.overlay, &tree.overlay_root, KEPT, diverged)?;
    assert!(
        graph_hashes(&mut live.0, overlay, KEPT)?.contains(&diverged_hash),
        "the overlay's diverged version is projected before the file matches its parent again"
    );
    write_and_sync(&tree.overlay, &tree.overlay_root, KEPT, &parent_bytes)?;

    assert!(
        !graph_hashes(&mut live.0, overlay, KEPT)?.contains(&diverged_hash),
        "the index run that inherits the parent's file deletes the overlay's own version"
    );
    assert_eq!(
        sync_flags(&mut conn, overlay, KEPT, &diverged_hash)?,
        (false, true),
        "the inherited-over overlay version no longer claims a graph copy"
    );
    Ok(())
}

/// A pinned parent file the overlay diverged and then deleted gets a tombstone: the index run
/// that writes it deletes the overlay's own version from the overlay's namespace.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn overlay_tombstone_retires_overlay_version() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_tombstone")? else {
        return Ok(());
    };
    let tree = Worktree::new(config)?;
    let mut conn = tree.conn()?;
    index_and_sync(&tree.parent)?;
    // The overlay pins the parent's version of the file, so its deletion is a tombstone.
    conn.execute(
        "INSERT INTO code_overlay_pins
            (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
         VALUES ($1, $2, $3, $4, $5)",
        &[
            &db::id_param(&tree.overlay.machine_id)?,
            &db::id_param(&tree.overlay.project_id)?,
            &KEPT,
            &db::id_param(&tree.parent.project_id)?,
            &hasher::content_hash(&std::fs::read(tree.parent_root.join(KEPT))?),
        ],
    )?;
    let diverged = b"pub fn kept() -> u8 { 43 }\n";
    let diverged_hash = hasher::content_hash(diverged);

    let overlay = &tree.overlay.project_id;
    write_and_sync(&tree.overlay, &tree.overlay_root, KEPT, diverged)?;
    assert!(
        graph_hashes(&mut live.0, overlay, KEPT)?.contains(&diverged_hash),
        "the overlay's diverged version is projected before the file is deleted"
    );
    std::fs::remove_file(tree.overlay_root.join(KEPT))?;
    index_and_sync(&tree.overlay)?;

    assert!(
        !graph_hashes(&mut live.0, overlay, KEPT)?.contains(&diverged_hash),
        "the index run that tombstones the parent's file deletes the overlay's own version"
    );
    assert_eq!(
        sync_flags(&mut conn, overlay, KEPT, &diverged_hash)?,
        (false, true),
        "the tombstoned overlay version no longer claims a graph copy"
    );
    Ok(())
}

/// An edit inside the worktree replaces the overlay's version: once the new version is synced,
/// the previous one is deleted from the overlay's namespace and its row is reset.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn overlay_edit_retires_previous_version() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_edit")? else {
        return Ok(());
    };
    let tree = Worktree::new(config)?;
    let mut conn = tree.conn()?;
    let first_hash = hasher::content_hash(FIRST);
    let second_hash = hasher::content_hash(SECOND);

    let overlay = &tree.overlay.project_id;
    write_and_sync(&tree.overlay, &tree.overlay_root, PATH, FIRST)?;
    assert!(
        graph_hashes(&mut live.0, overlay, PATH)?.contains(&first_hash),
        "the first overlay version is projected before the edit"
    );
    write_and_sync(&tree.overlay, &tree.overlay_root, PATH, SECOND)?;

    assert_eq!(
        graph_hashes(&mut live.0, overlay, PATH)?,
        set(&[&second_hash]),
        "the sync of the edited overlay file deletes the version it replaced"
    );
    assert_eq!(
        sync_flags(&mut conn, overlay, PATH, &first_hash)?,
        (false, true),
        "the replaced overlay version no longer claims a graph copy"
    );
    assert!(
        sync_flags(&mut conn, overlay, PATH, &second_hash)?.0,
        "the current overlay version stays projected"
    );
    Ok(())
}

/// An overlay edit that an index-only run records is projected later by `gcode graph sync-file`,
/// the per-file sync the daemon runs: once the edited version is synced, the version it replaced
/// is deleted from the overlay's namespace and its row is reset.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn overlay_edit_synced_by_sync_file_retires_previous_version() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_sync_file")? else {
        return Ok(());
    };
    let tree = Worktree::new(config)?;
    let mut conn = tree.conn()?;
    let first_hash = hasher::content_hash(FIRST);
    let second_hash = hasher::content_hash(SECOND);

    let overlay = &tree.overlay.project_id;
    write_and_sync(&tree.overlay, &tree.overlay_root, PATH, FIRST)?;
    std::fs::write(tree.overlay_root.join(PATH), SECOND)?;
    let index_only = IndexRequest {
        sync_projections: false,
        ..whole_tree_sync_request(&tree.overlay_root)
    };
    run_index_locked(&tree.overlay, index_only)?;
    assert_eq!(
        graph_hashes(&mut live.0, overlay, PATH)?,
        set(&[&first_hash]),
        "the index-only run leaves the edited version for the per-file sync"
    );

    crate::commands::graph::sync_file(&tree.overlay, PATH, false, Format::Json)?;

    assert_eq!(
        graph_hashes(&mut live.0, overlay, PATH)?,
        set(&[&second_hash]),
        "the per-file sync of the edited overlay file deletes the version it replaced"
    );
    assert_eq!(
        sync_flags(&mut conn, overlay, PATH, &first_hash)?,
        (false, true),
        "the replaced overlay version no longer claims a graph copy"
    );
    Ok(())
}

/// Seeds `hashes` as versions of `PATH` in `project`, projects each into `project`'s namespace,
/// and then deletes the path's selector, as a race between a sync and a deselecting run leaves it.
fn seed_deselected_versions(
    fixture: &mut PinFixture,
    client: &mut GraphClient,
    project: &str,
    hashes: &[&str],
) -> anyhow::Result<()> {
    for hash in hashes {
        fixture.version(
            project,
            PATH,
            hash,
            &format!("fn_{}", hash.replace('-', "_")),
        )?;
        project_version(&mut fixture.conn, client, project, project, hash)?;
    }
    mark_projected(&mut fixture.conn, project)?;
    fixture.conn.execute(
        "DELETE FROM code_indexed_file_states WHERE project_id = $1 AND file_path = $2",
        &[&db::id_param(project)?, &PATH],
    )?;
    Ok(())
}

/// A sync handed a path that lost its selector reconciles it. For a registry project that keeps
/// every version; for an overlay it deletes every unreferenced version of the path and the file
/// node with them.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn sync_of_deselected_overlay_path_retires_its_versions() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_reconcile")? else {
        return Ok(());
    };
    let mut fixture = PinFixture::new()?;
    let registry = fixture.source.clone();
    let overlay = fixture.ctx.project_id.clone();
    let hashes = ["hash-old", "hash-new"];
    seed_deselected_versions(&mut fixture, &mut live.0, &registry, &hashes)?;
    seed_deselected_versions(&mut fixture, &mut live.0, &overlay, &hashes)?;
    let overlay_ctx = Context {
        falkordb: Some(config),
        ..fixture.ctx.clone()
    };
    let registry_ctx = Context {
        project_id: registry.clone(),
        index_scope: ProjectIndexScope::Single,
        ..overlay_ctx.clone()
    };

    sync_after_index(
        &registry_ctx,
        &[PATH.to_string()],
        &[],
        &mut SilentProjectionProgress,
    )?;
    assert_eq!(
        graph_hashes(&mut live.0, &registry, PATH)?,
        set(&hashes),
        "a registry path that lost its selector keeps every version"
    );

    sync_after_index(
        &overlay_ctx,
        &[PATH.to_string()],
        &[],
        &mut SilentProjectionProgress,
    )?;
    assert_eq!(
        path_node_count(&mut live.0, &overlay, PATH)?,
        0,
        "an overlay path that lost its selector loses every version and its file node"
    );
    for hash in hashes {
        assert_eq!(
            sync_flags(&mut fixture.conn, &overlay, PATH, hash)?,
            (false, true),
            "retired overlay version {hash} no longer claims a graph copy"
        );
    }
    Ok(())
}

/// A parent file whose pin a re-pin removes, because the parent's next commit deletes it.
const GONE: &str = "gone_pinned.rs";

/// A parent file the parent's next commit leaves unchanged, so its pin stays.
const STAY: &str = "stay_pinned.rs";

/// The content hash of `rel` as it is on disk under `root`.
fn file_hash(root: &Path, rel: &str) -> anyhow::Result<String> {
    Ok(hasher::content_hash(&std::fs::read(root.join(rel))?))
}

/// Indexes the parent at `commit`, fast-forwards the overlay to it, pins the overlay to it with
/// `gcode pin`, indexes the overlay (which inherits every pinned path, so nothing but the pin
/// references it) and projects each of `paths`' pinned copies into the overlay's namespace with
/// the per-file sync.
fn pin_and_project(tree: &Worktree, commit: &str, paths: &[&str]) -> anyhow::Result<()> {
    index_and_sync(&tree.parent)?;
    tree.fast_forward_overlay(commit)?;
    tree.write_pin_marker(commit)?;
    pin::run(&tree.overlay, Format::Json)?;
    index_and_sync(&tree.overlay)?;
    let mut conn = tree.conn()?;
    let owned: Vec<String> = conn
        .query(
            "SELECT file_path FROM code_indexed_file_states WHERE project_id = $1",
            &[&db::id_param(&tree.overlay.project_id)?],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(
        paths
            .iter()
            .all(|path| !owned.iter().any(|own| own == path)),
        "the overlay inherits every pinned path, so only its pin references it: {owned:?}"
    );
    for path in paths {
        tree.sync_pinned_copy(path)?;
    }
    Ok(())
}

/// Moves the parent on: `KEPT` gets new content and `GONE` is deleted, in a new commit that the
/// parent indexes, the overlay fast-forwards to and the overlay's marker names. Returns the new
/// content hash of `KEPT`.
fn move_parent(tree: &Worktree) -> anyhow::Result<String> {
    std::fs::write(tree.parent_root.join(KEPT), b"pub fn kept() -> u8 { 2 }\n")?;
    if tree.parent_root.join(GONE).exists() {
        std::fs::remove_file(tree.parent_root.join(GONE))?;
    }
    let commit = tree.commit_parent("move the pinned files")?;
    index_and_sync(&tree.parent)?;
    tree.fast_forward_overlay(&commit)?;
    tree.write_pin_marker(&commit)?;
    file_hash(&tree.parent_root, KEPT)
}

/// A claimed re-pin keeps the overlay's graph copy of a version another machine still pins: the
/// pin lookup reads every machine's pins for the claimed overlay only, and refuses any other id.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn claimed_repin_preserves_the_version_another_machine_pins() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_foreign_pin")? else {
        return Ok(());
    };
    let tree = Worktree::claimable(config)?;
    let mut owner = tree.conn()?;
    let first = tree.parent_head()?;
    let inherited_hash = file_hash(&tree.parent_root, KEPT)?;
    pin_and_project(&tree, &first, &[KEPT])?;
    let overlay = db::id_param(&tree.overlay.project_id)?;
    let foreign_machine = uuid::Uuid::new_v4();
    assert_eq!(
        owner.execute(
            "INSERT INTO code_overlay_pins
                (machine_id, overlay_project_id, file_path, source_project_id, content_hash,
                 graph_projected)
             VALUES ($1, $2, $3, $4, $5, true)",
            &[
                &foreign_machine,
                &overlay,
                &KEPT,
                &db::id_param(&tree.parent.project_id)?,
                &inherited_hash,
            ],
        )?,
        1,
    );
    assert_eq!(
        graph_hashes(&mut live.0, &tree.overlay.project_id, KEPT)?,
        set(&[&inherited_hash]),
    );
    let _registration = RegisteredWorktree::register_under_existing_parent(
        &mut owner,
        &tree.parent.database_url,
        &tree.parent.project_id,
        &tree.overlay_root.to_string_lossy(),
    )?;
    let claimed = MaintenancePrincipal::issue(
        &mut owner,
        &tree.parent.database_url,
        &tree.parent.project_id,
        Some(&tree.overlay.project_id),
    )?;
    let ctx = Context {
        database_url: claimed.database_url.clone(),
        ..tree.overlay.clone()
    };
    let new_hash = move_parent(&tree)?;
    pin::run(&ctx, Format::Json)?;
    assert_eq!(tree.pins(&mut owner)?.get(KEPT), Some(&new_hash));
    assert_eq!(
        graph_hashes(&mut live.0, &tree.overlay.project_id, KEPT)?,
        set(&[&inherited_hash]),
        "the graph copy of the registry version still selected by the other machine must survive",
    );
    let mut managed = db::connect_readwrite(&claimed.database_url)?;
    let other_overlay = uuid::Uuid::new_v4();
    let denied = managed
        .query(
            "SELECT * FROM gobby_agent_auth.code_overlay_retirement_pin_hashes($1, $2)",
            &[&other_overlay, &KEPT],
        )
        .expect_err("the pin lookup refuses an id outside the overlay claim");
    assert_eq!(
        denied.code(),
        Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
    );
    Ok(())
}

/// `gcode pin` against a parent that moved on deletes from the overlay's namespace the copies
/// its new pins no longer name: the moved pin's old version, and every node of the path whose
/// pin it removed. The copy of a pin it left unchanged stays.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn repin_retires_unpinned_overlay_copy() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_repin")? else {
        return Ok(());
    };
    let tree = Worktree::new(config)?;
    let mut conn = tree.conn()?;
    std::fs::write(tree.parent_root.join(GONE), b"pub fn gone() -> u8 { 0 }\n")?;
    std::fs::write(tree.parent_root.join(STAY), b"pub fn stay() -> u8 { 0 }\n")?;
    let first = tree.commit_parent("add the pinned files")?;
    let old_kept = file_hash(&tree.parent_root, KEPT)?;
    let gone = file_hash(&tree.parent_root, GONE)?;
    let stay = file_hash(&tree.parent_root, STAY)?;
    let overlay = &tree.overlay.project_id;

    pin_and_project(&tree, &first, &[KEPT, GONE, STAY])?;
    assert_eq!(
        tree.pins(&mut conn)?,
        BTreeMap::from([
            (KEPT.to_string(), old_kept.clone()),
            (GONE.to_string(), gone.clone()),
            (STAY.to_string(), stay.clone()),
        ]),
        "the first pin names each tracked parent file's version"
    );
    for (path, hash) in [(KEPT, &old_kept), (GONE, &gone), (STAY, &stay)] {
        assert!(
            graph_hashes(&mut live.0, overlay, path)?.contains(hash),
            "the pinned copy of {path} is projected into the overlay's namespace before the re-pin"
        );
    }

    let new_kept = move_parent(&tree)?;
    pin::run(&tree.overlay, Format::Json)?;
    assert_eq!(
        tree.pins(&mut conn)?,
        BTreeMap::from([
            (KEPT.to_string(), new_kept.clone()),
            (STAY.to_string(), stay.clone()),
        ]),
        "the re-pin moves the edited file's pin and removes the deleted file's"
    );

    assert!(
        !graph_hashes(&mut live.0, overlay, KEPT)?.contains(&old_kept),
        "the re-pin deletes the copy of the version the moved pin no longer names"
    );
    assert_eq!(
        path_node_count(&mut live.0, overlay, GONE)?,
        0,
        "the re-pin deletes every node of the path whose pin it removed"
    );
    assert_eq!(
        graph_hashes(&mut live.0, overlay, STAY)?,
        set(&[&stay]),
        "the copy of a pin the re-pin left unchanged stays"
    );
    Ok(())
}

/// A re-pin that finds a path's lock held leaves that path's old copy in place. The pinned graph
/// sync of the moved pin, which runs under that lock, then deletes the copy of the version the
/// pin replaced, so the overlay's namespace holds only the version the pin names.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn pinned_sync_retires_the_copy_a_busy_repin_left() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_event_busy_repin")? else {
        return Ok(());
    };
    let tree = Worktree::new(config)?;
    let mut conn = tree.conn()?;
    let first = tree.parent_head()?;
    let old_kept = file_hash(&tree.parent_root, KEPT)?;
    let overlay = &tree.overlay.project_id;

    pin_and_project(&tree, &first, &[KEPT])?;
    assert!(
        graph_hashes(&mut live.0, overlay, KEPT)?.contains(&old_kept),
        "the pinned copy is projected into the overlay's namespace before the re-pin"
    );

    let new_kept = move_parent(&tree)?;
    let held = index_lock::lock_project_files(
        &tree.overlay,
        &[PathBuf::from(KEPT)],
        IndexLockPolicy::brief_index_flush_try(),
    )?;
    assert_eq!(
        held.acquired_files.len(),
        1,
        "the test holds the path's lock through the re-pin"
    );
    pin::run(&tree.overlay, Format::Json)?;
    drop(held);
    assert_eq!(
        tree.pins(&mut conn)?,
        BTreeMap::from([(KEPT.to_string(), new_kept.clone())]),
        "the re-pin moves the pin while the path is busy"
    );
    assert!(
        graph_hashes(&mut live.0, overlay, KEPT)?.contains(&old_kept),
        "a re-pin that finds the path busy leaves its copy for a later pass"
    );

    tree.sync_pinned_copy(KEPT)?;
    assert_eq!(
        graph_hashes(&mut live.0, overlay, KEPT)?,
        set(&[&new_kept]),
        "the pinned sync of the moved pin deletes the copy of the version it replaced"
    );
    Ok(())
}

/// Pins and projects the parent's `GONE` and `STAY`, moves the parent on so that `GONE` is
/// deleted, and runs `unpin`, the re-pin that removes `GONE`'s pin but leaves its copy. Checks
/// that the pin row is gone and the copy is still in the overlay's namespace, and returns the
/// pinned content hashes of `GONE` and `STAY`.
fn strand_removed_pin_copy(
    tree: &Worktree,
    client: &mut GraphClient,
    unpin: impl FnOnce(&Worktree) -> anyhow::Result<()>,
) -> anyhow::Result<(String, String)> {
    std::fs::write(tree.parent_root.join(GONE), b"pub fn gone() -> u8 { 0 }\n")?;
    std::fs::write(tree.parent_root.join(STAY), b"pub fn stay() -> u8 { 0 }\n")?;
    let first = tree.commit_parent("add the pinned files")?;
    let gone = file_hash(&tree.parent_root, GONE)?;
    let stay = file_hash(&tree.parent_root, STAY)?;
    let overlay = &tree.overlay.project_id;
    pin_and_project(tree, &first, &[GONE, STAY])?;
    assert!(
        graph_hashes(client, overlay, GONE)?.contains(&gone),
        "the pinned copy of {GONE} is projected into the overlay's namespace before the re-pin"
    );

    move_parent(tree)?;
    unpin(tree)?;

    let mut conn = tree.conn()?;
    assert!(
        !tree.pins(&mut conn)?.contains_key(GONE),
        "the re-pin removes the pin of the file the parent deleted"
    );
    assert!(
        graph_hashes(client, overlay, GONE)?.contains(&gone),
        "the re-pin leaves the removed pin's copy in the overlay's namespace"
    );
    Ok((gone, stay))
}

/// Runs `gcode repair` on the overlay under a maintenance binding that claims it, once the
/// overlay's checkout is registered as a worktree of the parent (whose `projects` row the
/// checkout seed already wrote). The overlay's state row first gets this binary's indexer
/// version, as an earlier repair's full run leaves it, so the run takes its incremental branch
/// and reads the graph. Returns the report the run prints.
fn repair_under_overlay_claim(tree: &Worktree) -> anyhow::Result<serde_json::Value> {
    let mut conn = tree.conn()?;
    let stamped = conn.execute(
        "UPDATE code_indexed_project_states SET indexer_version = $3
         WHERE machine_id = $1 AND project_id = $2",
        &[
            &db::id_param(&tree.overlay.machine_id)?,
            &db::id_param(&tree.overlay.project_id)?,
            &env!("CARGO_PKG_VERSION"),
        ],
    )?;
    assert_eq!(stamped, 1, "the overlay's index run wrote its state row");
    assert_eq!(
        api::project_indexer_version(
            &mut conn,
            &tree.overlay.machine_id,
            &tree.overlay.project_id
        )?
        .as_deref(),
        Some(env!("CARGO_PKG_VERSION")),
        "the overlay's state row carries this binary's indexer version"
    );
    let _registration = RegisteredWorktree::register_under_existing_parent(
        &mut conn,
        &tree.parent.database_url,
        &tree.parent.project_id,
        &tree.overlay_root.to_string_lossy(),
    )?;
    let claimed = MaintenancePrincipal::issue(
        &mut conn,
        &tree.parent.database_url,
        &tree.parent.project_id,
        Some(&tree.overlay.project_id),
    )?;
    let ctx = Context {
        database_url: claimed.database_url.clone(),
        ..tree.overlay.clone()
    };
    repair::run_json_report(&ctx)
}

/// Runs repair under the overlay's claim on a namespace holding the copy of `GONE` that a re-pin
/// stranded, then clears the overlay's namespace with `gcode graph clear`. Repair must take its
/// incremental branch, admit the claim (it runs the pin requeue) and retire no version, leaving
/// the stranded copy and the copy of the pin that still names `STAY`; the clear then removes
/// every node of `GONE`.
fn assert_stranded_copy_stays_until_namespace_clear(
    tree: &Worktree,
    client: &mut GraphClient,
    gone: &str,
    stay: &str,
) -> anyhow::Result<()> {
    let overlay = &tree.overlay.project_id;
    let report = repair_under_overlay_claim(tree)?;
    let backstop = &report["graph_reconcile"]["backstop"];
    assert_eq!(
        report["mode"], "repair",
        "repair takes its incremental branch: {report}"
    );
    assert!(
        backstop["requeued_pins"].is_u64(),
        "repair admits the overlay's claim and runs the pin requeue: {report}"
    );
    assert_eq!(
        backstop["retired_versions"], 0,
        "repair retires no version in a live overlay's namespace: {report}"
    );
    assert!(
        graph_hashes(client, overlay, GONE)?.contains(gone),
        "the stranded copy of {GONE} stays through repair under the overlay's claim"
    );
    assert_eq!(
        graph_hashes(client, overlay, STAY)?,
        set(&[stay]),
        "the copy of a pin that still names its version stays"
    );

    graph::clear(&tree.overlay, Format::Json)?;
    assert_eq!(
        path_node_count(client, overlay, GONE)?,
        0,
        "the clear of the overlay's namespace removes the stranded copy and its file node"
    );
    Ok(())
}

/// A re-pin that removes a pin whose path's lock is held leaves that pin's copy in the overlay's
/// namespace, and no later event names the path again. Repair under the overlay's claim retires
/// nothing in the live overlay, so the copy stays until the clear of the overlay's namespace.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn busy_unpin_copy_stays_through_repair_until_namespace_clear() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_stranded_busy_unpin")? else {
        return Ok(());
    };
    let tree = Worktree::claimable(config)?;
    let (gone, stay) = strand_removed_pin_copy(&tree, &mut live.0, |tree| {
        let held = index_lock::lock_project_files(
            &tree.overlay,
            &[PathBuf::from(GONE)],
            IndexLockPolicy::brief_index_flush_try(),
        )?;
        anyhow::ensure!(
            held.acquired_files.len() == 1,
            "the test holds the removed pin's path lock through the re-pin"
        );
        pin::run(&tree.overlay, Format::Json)
    })?;

    assert_stranded_copy_stays_until_namespace_clear(&tree, &mut live.0, &gone, &stay)
}

/// A re-pin whose graph cleanup fails after the pin rows are committed (here the graph store
/// refuses the credentials) leaves the removed pin's copy in the overlay's namespace, and no later
/// event names the path again. Repair under the overlay's claim retires nothing in the live
/// overlay, so the copy stays until the clear of the overlay's namespace.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn failed_unpin_retire_copy_stays_through_repair_until_namespace_clear() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_stranded_failed_unpin")? else {
        return Ok(());
    };
    let tree = Worktree::claimable(config.clone())?;
    let (gone, stay) = strand_removed_pin_copy(&tree, &mut live.0, |tree| {
        let refused = Context {
            falkordb: Some(FalkorConfig {
                password: Some("not-the-store-password".to_string()),
                ..config
            }),
            ..tree.overlay.clone()
        };
        pin::run(&refused, Format::Json)
    })?;

    assert_stranded_copy_stays_until_namespace_clear(&tree, &mut live.0, &gone, &stay)
}
