//! Path retirement against the PostgreSQL test hub and the isolated graph store
//! (`gobby_test_support::falkor_store`). Retirement takes no snapshot hold, so the store's save
//! schedule is not touched. Skipped when `GOBBY_TEST_FALKOR_PASSWORD` is unset.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use super::super::{RetireReport, retire_unreferenced_path_versions};
use crate::commands::index::run_index_locked;
use crate::config::{FalkorConfig, ProjectIndexScope};
use crate::db;
use crate::graph::code_graph::{self, CodeGraph};
use crate::index::indexer::IndexRequest;
use crate::index::{api, hasher};
use crate::models::IndexedFile;
use crate::projection::sync::{SilentProjectionProgress, sync_after_index};
use crate::visibility::pin_fixture::PinFixture;
use gobby_core::falkor::GraphClient;

const PATH: &str = "retired.rs";

/// Drops the uniquely named graph when the test ends, assertion failures included.
struct LiveGraph(GraphClient);

impl Drop for LiveGraph {
    fn drop(&mut self) {
        if let Err(error) = self.0.delete_graph() {
            eprintln!("could not delete the retire test graph: {error:#}");
        }
    }
}

/// The isolated store's config with a graph unique to this test, and a client on it, or `None`
/// when the isolated store is unconfigured and the test skips.
fn live_graph(prefix: &str) -> anyhow::Result<Option<(FalkorConfig, LiveGraph)>> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(None);
    };
    let config = FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
        graph_name: gobby_test_support::falkor_store::unique_graph_name(prefix),
    };
    let client = GraphClient::from_config(&config.connection_config(), &config.graph_name)?;
    Ok(Some((config, LiveGraph(client))))
}

/// The content hashes of `path`'s DEFINES and IMPORTS edges in `project`'s namespace.
fn graph_hashes(
    client: &mut GraphClient,
    project: &str,
    path: &str,
) -> anyhow::Result<BTreeSet<String>> {
    let params = HashMap::from([
        ("project".to_string(), format!("'{project}'")),
        ("path".to_string(), format!("'{path}'")),
    ]);
    Ok(client
        .query(
            "MATCH (:CodeFile {project: $project, path: $path})-[r:DEFINES|IMPORTS]->()
             RETURN DISTINCT r.content_hash AS h",
            Some(params),
        )?
        .iter()
        .filter_map(|row| row.get("h").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect())
}

/// The number of `path` nodes in `project`'s namespace: its file node and its symbols.
fn path_node_count(client: &mut GraphClient, project: &str, path: &str) -> anyhow::Result<i64> {
    let params = HashMap::from([
        ("project".to_string(), format!("'{project}'")),
        ("path".to_string(), format!("'{path}'")),
    ]);
    Ok(client
        .query(
            "MATCH (n {project: $project}) WHERE n.path = $path OR n.file_path = $path
             RETURN count(n) AS c",
            Some(params),
        )?
        .first()
        .and_then(|row| row.get("c"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(-1))
}

/// Writes the SQL facts of `(source, path, hash)` into `namespace`'s graph through the
/// production writer, as a projection of that version (or a pinned copy of it) would.
fn project_version(
    conn: &mut postgres::Client,
    client: &mut GraphClient,
    namespace: &str,
    source: &str,
    hash: &str,
) -> anyhow::Result<()> {
    let facts = db::read_version_graph_facts(conn, source, PATH, hash)?;
    CodeGraph::new(namespace, client).sync_file(
        &facts.file_path,
        &facts.content_hash,
        &facts.imports,
        &facts.definitions,
        &facts.calls,
        &facts.inheritance,
        false,
    )?;
    Ok(())
}

/// Records every version of `PATH` in `project` as projected.
fn mark_projected(conn: &mut postgres::Client, project: &str) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE code_indexed_files SET graph_synced = true, graph_sync_attempted_at = now()
         WHERE project_id = $1 AND file_path = $2",
        &[&db::id_param(project)?, &PATH],
    )?;
    Ok(())
}

/// `(graph_synced, graph_sync_attempted_at IS NULL)` of one version row.
fn sync_flags(
    conn: &mut postgres::Client,
    project: &str,
    path: &str,
    hash: &str,
) -> anyhow::Result<(bool, bool)> {
    let row = conn.query_one(
        "SELECT graph_synced, graph_sync_attempted_at IS NULL FROM code_indexed_files
         WHERE project_id = $1 AND file_path = $2 AND content_hash = $3",
        &[&db::id_param(project)?, &path, &hash],
    )?;
    Ok((row.get(0), row.get(1)))
}

/// Seeds each of `hashes` as an overlay version of `PATH` in that order, so the last one holds
/// this machine's selector, and projects each into the overlay's graph namespace.
fn seed_overlay_versions(
    fixture: &mut PinFixture,
    client: &mut GraphClient,
    hashes: &[&str],
) -> anyhow::Result<String> {
    let overlay = fixture.ctx.project_id.clone();
    for hash in hashes {
        fixture.version(
            &overlay,
            PATH,
            hash,
            &format!("fn_{}", hash.replace('-', "_")),
        )?;
        project_version(&mut fixture.conn, client, &overlay, &overlay, hash)?;
    }
    mark_projected(&mut fixture.conn, &overlay)?;
    Ok(overlay)
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

/// A version no selector or pin names is deleted from the graph, and its row's `graph_synced`
/// is reset with no attempt recorded; the selected version keeps its graph copy and its flag.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn retire_resets_graph_synced_and_deletes_version() -> anyhow::Result<()> {
    let Some((_config, mut live)) = live_graph("gcode_retire_resets")? else {
        return Ok(());
    };
    let mut fixture = PinFixture::new()?;
    let overlay = seed_overlay_versions(&mut fixture, &mut live.0, &["hash-old", "hash-new"])?;
    assert_eq!(
        graph_hashes(&mut live.0, &overlay, PATH)?,
        set(&["hash-old", "hash-new"]),
        "both versions are projected before the retire"
    );

    let report = retire_unreferenced_path_versions(
        &mut CodeGraph::new(&overlay, &mut live.0),
        &mut fixture.conn,
        &overlay,
        PATH,
    )?;

    assert_eq!(
        graph_hashes(&mut live.0, &overlay, PATH)?,
        set(&["hash-new"]),
        "the unreferenced version is deleted from the graph and the selected one stays"
    );
    assert_eq!(
        report,
        RetireReport {
            retired_hashes: vec!["hash-old".to_string()],
            file_node_deleted: false,
        },
        "the report names the retired version and keeps the file node"
    );
    assert_eq!(
        sync_flags(&mut fixture.conn, &overlay, PATH, "hash-old")?,
        (false, true),
        "the retired version's row no longer claims a graph copy and records no attempt"
    );
    assert_eq!(
        sync_flags(&mut fixture.conn, &overlay, PATH, "hash-new")?,
        (true, false),
        "the selected version keeps its projection flag"
    );
    Ok(())
}

/// With no selector and no pin left for the path, every graph version goes and the bare file
/// node goes with them.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn retire_of_every_version_deletes_the_file_node() -> anyhow::Result<()> {
    let Some((_config, mut live)) = live_graph("gcode_retire_file_node")? else {
        return Ok(());
    };
    let mut fixture = PinFixture::new()?;
    let overlay = seed_overlay_versions(&mut fixture, &mut live.0, &["hash-old", "hash-new"])?;
    fixture.conn.execute(
        "DELETE FROM code_indexed_file_states WHERE project_id = $1 AND file_path = $2",
        &[&db::id_param(&overlay)?, &PATH],
    )?;

    let report = retire_unreferenced_path_versions(
        &mut CodeGraph::new(&overlay, &mut live.0),
        &mut fixture.conn,
        &overlay,
        PATH,
    )?;

    assert_eq!(
        path_node_count(&mut live.0, &overlay, PATH)?,
        0,
        "no file node or symbol of the deselected path is left in the graph"
    );
    assert!(
        report.file_node_deleted,
        "the report records the file node deletion: {report:?}"
    );
    Ok(())
}

/// Once a deselected path is retired, a second graph sync of that path projects nothing: no
/// selector and no pin names it, so the sync skips it with no graph write, the retired rows stay
/// reset and nothing of the path comes back into the graph.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn second_sync_after_retire_projects_nothing() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_second_sync")? else {
        return Ok(());
    };
    let mut fixture = PinFixture::new()?;
    let overlay = seed_overlay_versions(&mut fixture, &mut live.0, &["hash-old", "hash-new"])?;
    fixture.conn.execute(
        "DELETE FROM code_indexed_file_states WHERE project_id = $1 AND file_path = $2",
        &[&db::id_param(&overlay)?, &PATH],
    )?;
    assert_eq!(
        graph_hashes(&mut live.0, &overlay, PATH)?,
        set(&["hash-old", "hash-new"]),
        "both versions are projected before the retire"
    );
    let ctx = crate::config::Context {
        falkordb: Some(config),
        ..fixture.ctx.clone()
    };

    retire_unreferenced_path_versions(
        &mut CodeGraph::new(&overlay, &mut live.0),
        &mut fixture.conn,
        &overlay,
        PATH,
    )?;
    let second = sync_after_index(
        &ctx,
        &[PATH.to_string()],
        &[],
        &mut SilentProjectionProgress,
    )?;

    assert_eq!(
        (
            second.graph.synced_files,
            second.graph.skipped_files,
            second.graph.failed_files,
            second.graph.error.is_none(),
        ),
        (0, 1, 0, true),
        "the second sync skips the retired path with no graph write and no error: {:?}",
        second.graph
    );
    assert_eq!(
        path_node_count(&mut live.0, &overlay, PATH)?,
        0,
        "nothing of the retired path is in the graph after the second sync"
    );
    for hash in ["hash-old", "hash-new"] {
        assert_eq!(
            sync_flags(&mut fixture.conn, &overlay, PATH, hash)?,
            (false, true),
            "the second sync leaves retired version {hash} reset with no attempt"
        );
    }
    Ok(())
}

/// A version another machine still selects keeps its graph copy and its flag; the unreferenced
/// version beside it is retired.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn retire_keeps_version_selected_on_other_machine() -> anyhow::Result<()> {
    let Some((_config, mut live)) = live_graph("gcode_retire_other_machine")? else {
        return Ok(());
    };
    let mut fixture = PinFixture::new()?;
    let overlay = seed_overlay_versions(
        &mut fixture,
        &mut live.0,
        &["hash-elsewhere", "hash-old", "hash-new"],
    )?;
    let foreign = uuid::Uuid::new_v4().to_string();
    crate::test_env::seed_test_machine(&mut fixture.conn, &foreign).map_err(anyhow::Error::msg)?;
    let root = Path::new("/tmp/pin-test");
    api::upsert_project_seed(
        &mut fixture.conn,
        &foreign,
        &overlay,
        root,
        api::IndexWriteMode::Overlay,
    )?;
    api::file_state::upsert_file_state(
        &mut fixture.conn,
        &foreign,
        &IndexedFile {
            id: IndexedFile::make_id(&overlay, PATH, "hash-elsewhere"),
            project_id: overlay.clone(),
            file_path: PATH.to_string(),
            language: "rust".to_string(),
            content_hash: "hash-elsewhere".to_string(),
            symbol_count: 1,
            byte_size: 1,
            indexed_at: String::new(),
        },
        root,
        api::IndexWriteMode::Overlay,
    )?;

    retire_unreferenced_path_versions(
        &mut CodeGraph::new(&overlay, &mut live.0),
        &mut fixture.conn,
        &overlay,
        PATH,
    )?;

    assert_eq!(
        graph_hashes(&mut live.0, &overlay, PATH)?,
        set(&["hash-elsewhere", "hash-new"]),
        "the version another machine selects stays, the unreferenced one is retired"
    );
    assert_eq!(
        sync_flags(&mut fixture.conn, &overlay, PATH, "hash-elsewhere")?,
        (true, false),
        "the version another machine selects keeps its projection flag"
    );
    Ok(())
}

/// A pinned copy in the overlay's namespace, which the overlay's own file shadows, stays while
/// the pin names it; the unreferenced overlay version beside it is retired.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn retire_keeps_pinned_version() -> anyhow::Result<()> {
    let Some((_config, mut live)) = live_graph("gcode_retire_pinned")? else {
        return Ok(());
    };
    let mut fixture = PinFixture::new()?;
    let parent = fixture.parent();
    let overlay = fixture.ctx.project_id.clone();
    fixture.version(&parent, PATH, "hash-pinned", "fn_pinned")?;
    fixture.pin(&parent, PATH, "hash-pinned")?;
    project_version(
        &mut fixture.conn,
        &mut live.0,
        &overlay,
        &parent,
        "hash-pinned",
    )?;
    seed_overlay_versions(&mut fixture, &mut live.0, &["hash-old", "hash-new"])?;

    retire_unreferenced_path_versions(
        &mut CodeGraph::new(&overlay, &mut live.0),
        &mut fixture.conn,
        &overlay,
        PATH,
    )?;

    assert_eq!(
        graph_hashes(&mut live.0, &overlay, PATH)?,
        set(&["hash-pinned", "hash-new"]),
        "the pinned copy stays, the unreferenced overlay version is retired"
    );
    Ok(())
}

/// A retired version selected again through the index path is projected again: the index run
/// leaves the version pending for the graph, and the graph sync of the path writes it back.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn retired_version_selected_again_is_projected_again() -> anyhow::Result<()> {
    let Some((config, mut live)) = live_graph("gcode_retire_reselect")? else {
        return Ok(());
    };
    let database_url = crate::test_env::postgres_test_database_url("path retirement tests");
    let mut conn = db::connect_readwrite(&database_url)?;
    let parent = std::env::temp_dir().canonicalize()?;
    let root = tempfile::tempdir_in(parent)?;
    let project_id = uuid::Uuid::new_v4().to_string();
    let _cleanup = ProjectCleanup {
        database_url: database_url.clone(),
        project_id: project_id.clone(),
    };
    crate::test_env::seed_test_checkout(&mut conn, &project_id, root.path())
        .map_err(anyhow::Error::msg)?;
    let ctx = crate::config::Context {
        database_url,
        project_root: root.path().to_path_buf(),
        project_id: project_id.clone(),
        quiet: true,
        falkordb: Some(config),
        qdrant: None,
        embedding: None,
        code_vectors: crate::config::CodeVectorSettings::default(),
        machine_id: gobby_core::machine::read_local_machine_id()?,
        runtime_config_capture_degraded: false,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: ProjectIndexScope::Single,
    };
    let first = b"pub fn first_version() -> u8 { 1 }\n";
    let second = b"pub fn second_version() -> u8 { 2 }\n";
    let first_hash = hasher::content_hash(first);
    let second_hash = hasher::content_hash(second);
    let index_and_project = |contents: &[u8]| -> anyhow::Result<()> {
        std::fs::write(root.path().join(PATH), contents)?;
        run_index_locked(&ctx, explicit_request(root.path()))?;
        sync_after_index(
            &ctx,
            &[PATH.to_string()],
            &[],
            &mut SilentProjectionProgress,
        )?;
        Ok(())
    };
    index_and_project(first)?;
    index_and_project(second)?;
    assert_eq!(
        graph_hashes(&mut live.0, &project_id, PATH)?,
        set(&[&first_hash, &second_hash]),
        "both indexed versions are projected before the retire"
    );

    code_graph::with_code_graph(&ctx, |graph| {
        retire_unreferenced_path_versions(graph, &mut conn, &project_id, PATH)
    })?;
    assert_eq!(
        graph_hashes(&mut live.0, &project_id, PATH)?,
        set(&[&second_hash]),
        "the deselected first version is retired from the graph"
    );

    std::fs::write(root.path().join(PATH), first)?;
    run_index_locked(&ctx, explicit_request(root.path()))?;
    assert!(
        !sync_flags(&mut conn, &project_id, PATH, &first_hash)?.0,
        "the index run that selects the retired version again leaves it pending for the graph"
    );
    sync_after_index(
        &ctx,
        &[PATH.to_string()],
        &[],
        &mut SilentProjectionProgress,
    )?;
    assert!(
        graph_hashes(&mut live.0, &project_id, PATH)?.contains(&first_hash),
        "the graph sync of the path writes the selected version back"
    );
    Ok(())
}

/// An explicit-file index run of `PATH` that leaves projection to the pending-sync worker, the
/// request the git hook sends.
fn explicit_request(root: &Path) -> IndexRequest {
    IndexRequest {
        project_root: root.to_path_buf(),
        path_filter: None,
        explicit_files: vec![PathBuf::from(root).join(PATH)],
        full: false,
        require_cpp_semantics: false,
        sync_projections: false,
    }
}

/// Deletes the registry test project's rows when the test ends, assertion failures included.
struct ProjectCleanup {
    database_url: String,
    project_id: String,
}

impl Drop for ProjectCleanup {
    fn drop(&mut self) {
        let result = db::connect_readwrite(&self.database_url).and_then(|mut conn| {
            let project_id = db::id_param(&self.project_id)?;
            let mut tx = conn.transaction()?;
            for table in [
                "code_indexed_file_states",
                "code_indexed_project_states",
                "code_calls",
                "code_inheritance",
                "code_imports",
                "code_content_chunks",
                "code_symbols",
                "code_indexed_files",
                "project_checkouts",
            ] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE project_id = $1"),
                    &[&project_id],
                )?;
            }
            tx.execute(
                "DELETE FROM code_indexed_projects WHERE id = $1",
                &[&project_id],
            )?;
            tx.execute("DELETE FROM projects WHERE id = $1", &[&project_id])?;
            tx.commit()?;
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("could not remove the retire test project: {error:#}");
        }
    }
}
