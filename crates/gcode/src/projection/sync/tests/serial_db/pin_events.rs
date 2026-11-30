//! A pin whose source left the overlay's checkout, driven through `gcode pin`, `gcode graph
//! sync-file` and the projection sync's vector step against the PostgreSQL test hub and the
//! isolated graph store (`gobby_test_support::falkor_store`). The vector step that retires the
//! pin deletes the pinned copy from the overlay's graph namespace. Skipped when
//! `GOBBY_TEST_FALKOR_PASSWORD` is unset.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::super::test_context;
use super::{ProjectCleanup, collection_only_vector_service, direct_vector_lifecycle};
use crate::commands::index::run_index_locked;
use crate::commands::pin;
use crate::config::{Context, FalkorConfig, ProjectIndexScope};
use crate::db;
use crate::index::hasher;
use crate::index::indexer::IndexRequest;
use crate::output::Format;
use crate::projection::sync::{ProjectionFileSyncOutcome, VectorProjectionState};
use gobby_core::falkor::GraphClient;

/// The parent file the overlay pins and never has in its own checkout.
const PINNED: &str = "pinned.rs";

/// Drops the uniquely named graph when the test ends, assertion failures included.
struct LiveGraph(GraphClient);

impl Drop for LiveGraph {
    fn drop(&mut self) {
        if let Err(error) = self.0.delete_graph() {
            eprintln!("could not delete the pin event test graph: {error:#}");
        }
    }
}

/// Runs a graph query bound to `project` and `path` and returns its rows.
fn path_rows(
    client: &mut GraphClient,
    query: &str,
    project: &str,
    path: &str,
) -> anyhow::Result<Vec<HashMap<String, serde_json::Value>>> {
    let params = HashMap::from([
        ("project".to_string(), format!("'{project}'")),
        ("path".to_string(), format!("'{path}'")),
    ]);
    client.query(query, Some(params))
}

/// The content hashes of `path`'s DEFINES and IMPORTS edges in `project`'s namespace.
fn graph_hashes(
    client: &mut GraphClient,
    project: &str,
    path: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(path_rows(
        client,
        "MATCH (:CodeFile {project: $project, path: $path})-[r:DEFINES|IMPORTS]->()
         RETURN DISTINCT r.content_hash AS h",
        project,
        path,
    )?
    .iter()
    .filter_map(|row| row.get("h").and_then(serde_json::Value::as_str))
    .map(str::to_string)
    .collect())
}

/// The number of `path` nodes in `project`'s namespace: its file node and its symbols.
fn path_node_count(client: &mut GraphClient, project: &str, path: &str) -> anyhow::Result<i64> {
    Ok(path_rows(
        client,
        "MATCH (n {project: $project}) WHERE n.path = $path OR n.file_path = $path
         RETURN count(n) AS c",
        project,
        path,
    )?
    .first()
    .and_then(|row| row.get("c"))
    .and_then(serde_json::Value::as_i64)
    .unwrap_or(-1))
}

/// Runs git in `dir` with a fixed identity, no signing and an empty hooks directory, so the
/// operator's global hooks never run, and returns its standard output.
fn git(dir: &Path, hooks: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Gcode Test",
            "-c",
            "user.email=gcode@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
        ])
        .arg(format!("core.hooksPath={}", hooks.display()))
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// Deletes every row the real index run wrote for the parent project when the test ends.
struct ParentCleanup {
    database_url: String,
    project_id: String,
}

impl Drop for ParentCleanup {
    fn drop(&mut self) {
        let result = db::connect_readwrite(&self.database_url).and_then(|mut conn| {
            let project_id = db::id_param(&self.project_id)?;
            let mut tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1 OR source_project_id = $1",
                &[&project_id],
            )?;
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
            eprintln!("could not remove the pin event parent project: {error:#}");
        }
    }
}

/// The overlay's pin rows for `path`, as content hashes.
fn pinned_hashes(
    conn: &mut postgres::Client,
    overlay: &str,
    path: &str,
) -> anyhow::Result<Vec<String>> {
    Ok(conn
        .query(
            "SELECT content_hash FROM code_overlay_pins
             WHERE overlay_project_id = $1 AND file_path = $2",
            &[&db::id_param(overlay)?, &path],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// The overlay pins a parent file its own checkout lacks, and its pinned copy is projected. The
/// projection sync's vector step finds the source missing and retires the pin; the copy of the
/// version that pin named is deleted from the overlay's namespace with its file node.
#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn missing_source_retire_drops_copy() -> anyhow::Result<()> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(());
    };
    let config = FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
        graph_name: gobby_test_support::falkor_store::unique_graph_name(
            "gcode_retire_missing_source",
        ),
    };
    let mut live = LiveGraph(GraphClient::from_config(
        &config.connection_config(),
        &config.graph_name,
    )?);
    let database_url = crate::test_env::postgres_test_database_url("pin event retirement");
    let mut conn = db::connect_readwrite(&database_url)?;

    let base = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
    let hooks = base.path().join("hooks");
    let parent_root = base.path().join("parent");
    let overlay_root = base.path().join("overlay");
    for dir in [&hooks, &parent_root, &overlay_root] {
        std::fs::create_dir_all(dir)?;
    }
    let pinned_source = b"pub fn pinned() -> u8 { 0 }\n";
    let pinned_hash = hasher::content_hash(pinned_source);
    std::fs::write(parent_root.join(PINNED), pinned_source)?;
    git(&parent_root, &hooks, &["init", "-q"])?;
    git(&parent_root, &hooks, &["add", "."])?;
    git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"])?;
    let commit = git(&parent_root, &hooks, &["rev-parse", "HEAD"])?;

    let parent_id = super::unique_project_id();
    let overlay_id = super::unique_project_id();
    let _parent_cleanup = ParentCleanup {
        database_url: database_url.clone(),
        project_id: parent_id.clone(),
    };
    let _overlay_cleanup = ProjectCleanup::new(&mut conn, &database_url, &overlay_id);
    crate::test_env::seed_test_checkout(&mut conn, &parent_id, &parent_root)
        .map_err(anyhow::Error::msg)?;
    let parent = Context {
        database_url: database_url.clone(),
        project_root: parent_root.clone(),
        project_id: parent_id.clone(),
        falkordb: Some(config),
        ..test_context()
    };
    run_index_locked(
        &parent,
        IndexRequest {
            project_root: parent_root.clone(),
            path_filter: None,
            explicit_files: Vec::new(),
            full: false,
            require_cpp_semantics: false,
            sync_projections: false,
        },
    )?;

    std::fs::create_dir_all(overlay_root.join(".gobby"))?;
    std::fs::write(
        overlay_root.join(".gobby").join("isolation.json"),
        serde_json::json!({
            "parent_project_path": parent_root.to_string_lossy(),
            "parent_project_id": parent_id,
            "base_commit": commit,
            "ancestor_checkout_path": parent_root.to_string_lossy(),
            "ancestor_checkout_identity": parent_id,
        })
        .to_string(),
    )?;
    let mut overlay = Context {
        project_root: overlay_root.clone(),
        project_id: overlay_id.clone(),
        index_scope: ProjectIndexScope::Overlay {
            overlay_project_id: overlay_id.clone(),
            overlay_root: overlay_root.clone(),
            parent_project_id: parent_id,
            parent_root: PathBuf::from(&parent_root),
        },
        ..parent.clone()
    };
    pin::run(&overlay, Format::Json)?;
    assert_eq!(
        pinned_hashes(&mut conn, &overlay_id, PINNED)?,
        vec![pinned_hash.clone()],
        "the pin names the parent's version of the file"
    );
    crate::commands::graph::sync_file(&overlay, PINNED, false, Format::Json)?;
    assert_eq!(
        graph_hashes(&mut live.0, &overlay_id, PINNED)?,
        vec![pinned_hash.clone()],
        "the pinned copy is projected into the overlay's namespace before its source goes missing"
    );

    let server = collection_only_vector_service(&mut overlay);
    let lifecycle = direct_vector_lifecycle(&overlay);
    let mut state = VectorProjectionState {
        ctx: &overlay,
        conn,
        lifecycle,
    };
    let outcome = state.sync_file(PINNED)?;
    server
        .join()
        .map_err(|_| anyhow::anyhow!("the collection service panicked"))?;
    assert_eq!(
        outcome,
        ProjectionFileSyncOutcome::SkippedMissingIndexedFile,
        "the vector step skips the pinned path whose source is missing"
    );
    assert!(
        pinned_hashes(&mut state.conn, &overlay_id, PINNED)?.is_empty(),
        "the vector step retires the pin of the missing source"
    );

    assert_eq!(
        path_node_count(&mut live.0, &overlay_id, PINNED)?,
        0,
        "the step that retires the pin deletes its copy and file node from the overlay's namespace"
    );
    Ok(())
}
