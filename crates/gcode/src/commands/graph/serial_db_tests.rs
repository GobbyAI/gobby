//! Graph lifecycle commands against the PostgreSQL test hub and the isolated graph store
//! (`gobby_test_support::falkor_store`). The snapshot hold is observed, never taken, so the
//! store's save schedule is not touched. Skipped when `GOBBY_TEST_FALKOR_PASSWORD` is unset.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::clear_project_graph;
use crate::commands::graph::projects::read_graph_project_ids;
use crate::config::{Context, FalkorConfig, ProjectIndexScope};
use crate::db;
use crate::graph::code_graph::hold_observer::{HoldEvent, observe_holds};
use crate::visibility::grant_fixture::{MaintenancePrincipal, RegisteredWorktree, path_overlay_id};
use crate::visibility::pin_fixture::PinFixture;
use gobby_core::falkor::GraphClient;

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn failed_worktree_registration_preserves_the_existing_parent() -> anyhow::Result<()> {
    let url = crate::test_env::postgres_test_database_url("worktree registration");
    let mut owner = db::connect_readwrite(&url)?;
    let parent_id = uuid::Uuid::new_v4();
    let parent_name = format!("existing-parent-{parent_id}");
    owner.execute(
        "INSERT INTO projects (id, name) VALUES ($1, $2)",
        &[&parent_id, &parent_name],
    )?;

    let result = RegisteredWorktree::register(
        &mut owner,
        &url,
        &parent_id.to_string(),
        &format!("/tmp/duplicate-parent-{parent_id}"),
    );
    let surviving_name: Option<String> = owner
        .query_opt("SELECT name FROM projects WHERE id = $1", &[&parent_id])?
        .map(|row| row.get(0));
    owner.execute("DELETE FROM projects WHERE id = $1", &[&parent_id])?;

    let Err(error) = result else {
        panic!("registration should fail on the duplicate parent id");
    };
    assert_eq!(
        error
            .downcast_ref::<postgres::Error>()
            .and_then(postgres::Error::code),
        Some(&postgres::error::SqlState::UNIQUE_VIOLATION),
    );
    assert_eq!(
        surviving_name.as_deref(),
        Some(parent_name.as_str()),
        "the pre-existing parent must survive the failed registration",
    );
    Ok(())
}

#[derive(serde::Deserialize)]
struct OrphanCase {
    name: String,
    selected: bool,
    registered: bool,
    orphaned: bool,
}

fn exercise_orphan_clear(case_name: &str) -> anyhow::Result<()> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(());
    };
    let cases: Vec<OrphanCase> = serde_json::from_str(include_str!(
        "../../../../../tests/fixtures/code_index_orphan_cases.json"
    ))?;
    let case = cases
        .into_iter()
        .find(|case| case.name == case_name)
        .expect("fixture contains the requested orphan case");
    let graph = FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
        graph_name: gobby_test_support::falkor_store::unique_graph_name("gcode_orphan_clear"),
    };
    let mut graph_client = LiveGraph(GraphClient::from_config(
        &graph.connection_config(),
        &graph.graph_name,
    )?);
    let mut target = projected_pin_fixture()?;
    let project_id = db::id_param(&target.ctx.project_id)?;
    target.conn.execute(
        "DELETE FROM code_indexed_project_states WHERE project_id = $1",
        &[&project_id],
    )?;
    graph_client.0.query(
        &format!("CREATE (:CodeFile {{project: '{project_id}', path: 'pinned.rs'}})"),
        None,
    )?;
    let owner_url = target.ctx.database_url.clone();
    let principal =
        MaintenancePrincipal::issue(&mut target.conn, &owner_url, &target.ctx.project_id, None)?;

    // Maintenance selected this id while it had neither a registry row nor a selector.
    // Publish the revival after issuance to exercise the clear-time decision.
    let remote = uuid::Uuid::new_v4();
    if case.selected {
        crate::test_env::seed_test_machine(&mut target.conn, &remote.to_string())
            .map_err(anyhow::Error::msg)?;
        target.conn.execute(
            "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
             VALUES ($1, $2, '/tmp/foreign-checkout')",
            &[&remote, &project_id],
        )?;
    }
    if case.registered {
        target.conn.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&project_id, &format!("adopted-{project_id}")],
        )?;
    }
    let (qdrant_url, vector_requests) = crate::vector::code_symbols::tests::spawn_http_responses(
        vec![(200, serde_json::json!({"result": true}))],
    );
    let ctx = Context {
        database_url: principal.database_url.clone(),
        project_root: PathBuf::new(),
        falkordb: Some(graph),
        qdrant: Some(crate::config::QdrantConfig {
            url: Some(qdrant_url.clone()),
            api_key: None,
        }),
        embedding: Some(crate::config::EmbeddingConfig {
            api_base: "http://127.0.0.1:9/v1".to_string(),
            model: "unused".to_string(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 10,
        }),
        index_scope: ProjectIndexScope::Single,
        ..target.ctx.clone()
    };
    let format = crate::output::Format::Json;
    let (graph_result, _) = observe_holds(|| super::clear_with_mode(&ctx, format, true));
    let vector_result = crate::commands::vector::clear_with_mode(&ctx, true, format, true);
    if vector_result.is_err() {
        // Finish the one-response server after a pre-store refusal. Its recorded method
        // distinguishes this fixture request from a destructive collection request.
        reqwest::blocking::get(&qdrant_url)?.error_for_status()?;
    }
    let vector_requests = vector_requests
        .join()
        .expect("collect vector store requests");
    let vector_deleted = vector_requests[0].starts_with("DELETE ");
    let nodes = namespace_node_count(&mut graph_client.0, &ctx.project_id)?;
    let pins = pin_projection_state(&mut target.conn, &ctx.project_id)?;
    if case.selected {
        target.conn.execute(
            "DELETE FROM code_indexed_project_states WHERE project_id = $1 AND machine_id = $2",
            &[&project_id, &remote],
        )?;
        target
            .conn
            .execute("DELETE FROM machines WHERE id = $1", &[&remote])?;
    }
    if case.registered {
        target
            .conn
            .execute("DELETE FROM projects WHERE id = $1", &[&project_id])?;
    }
    assert_eq!(
        (nodes, vector_deleted),
        (i64::from(!case.orphaned), case.orphaned),
        "{}: orphan-only clear must preserve both projections when the namespace revived",
        case.name
    );
    assert_eq!(
        pins,
        vec![(true, false)],
        "clear must preserve the pin flags"
    );
    for result in [graph_result, vector_result] {
        assert_eq!(result.is_ok(), case.orphaned, "{case_name}: {result:?}");
        if let Err(error) = result {
            assert_eq!(
                error
                    .downcast_ref::<crate::cli_error::CliError>()
                    .map(|error| error.code),
                Some("code_project_no_longer_orphaned"),
            );
        }
    }
    if case.orphaned {
        let wrong_project = Context {
            project_id: uuid::Uuid::new_v4().to_string(),
            ..ctx
        };
        let error = super::clear_with_mode(&wrong_project, format, true)
            .expect_err("maintenance binding may check only its own project");
        assert!(matches!(
            error.downcast_ref::<gobby_core::grant::GrantError>(),
            Some(gobby_core::grant::GrantError::Unauthorized(code)) if code == "claims_mismatch"
        ));
    }
    Ok(())
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn orphan_clear_preserves_a_namespace_reselected_on_another_machine() -> anyhow::Result<()> {
    exercise_orphan_clear("foreign_selection")?;
    Ok(())
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn orphan_clear_preserves_an_adopted_namespace_that_gained_a_registry_row() -> anyhow::Result<()> {
    exercise_orphan_clear("adopted_then_registered")?;
    Ok(())
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn orphan_clear_removes_a_namespace_that_stayed_orphaned() -> anyhow::Result<()> {
    exercise_orphan_clear("still_orphaned")?;
    Ok(())
}

/// The vector clear entry point a no-embedding row drives.
#[derive(Debug, Clone, Copy)]
enum VectorClear {
    Clear,
    Drop,
    Scheduled,
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn vector_clear_needs_no_embedding_source() -> anyhow::Result<()> {
    exercise_vector_clear_without_embedding(VectorClear::Clear)
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn vector_drop_needs_no_embedding_source() -> anyhow::Result<()> {
    exercise_vector_clear_without_embedding(VectorClear::Drop)
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn scheduled_clear_needs_no_embedding_source() -> anyhow::Result<()> {
    exercise_vector_clear_without_embedding(VectorClear::Scheduled)
}

/// Clears one project's vectors with a vector store configured and no embedding source.
/// Clearing never embeds, so it must reach the store and reset the vector sync stamp.
fn exercise_vector_clear_without_embedding(entry: VectorClear) -> anyhow::Result<()> {
    let graph = match entry {
        VectorClear::Scheduled => {
            // The scheduled clear covers the graph projection too, so this row fails rather
            // than skips when the isolated graph store is absent.
            let store = gobby_test_support::falkor_store::isolated_falkor()?.ok_or_else(|| {
                anyhow::anyhow!(
                    "scheduled clear row requires the isolated graph store; isolated_falkor() found none"
                )
            })?;
            Some(FalkorConfig {
                host: store.host,
                port: store.port,
                password: Some(store.password),
                graph_name: gobby_test_support::falkor_store::unique_graph_name(
                    "gcode_vector_clear",
                ),
            })
        }
        VectorClear::Clear | VectorClear::Drop => None,
    };
    let mut target = projected_pin_fixture()?;
    let overlay = target.ctx.project_id.clone();
    let project_id = db::id_param(&overlay)?;
    target.version(&overlay, "own.rs", "own-hash", "own_fn")?;
    target.conn.execute(
        "UPDATE code_indexed_files SET vectors_synced = true WHERE project_id = $1",
        &[&project_id],
    )?;
    let mut graph_client = match &graph {
        Some(graph) => {
            let mut client = LiveGraph(GraphClient::from_config(
                &graph.connection_config(),
                &graph.graph_name,
            )?);
            client.0.query(
                &format!("CREATE (:CodeFile {{project: '{project_id}', path: 'own.rs'}})"),
                None,
            )?;
            Some(client)
        }
        None => None,
    };
    let owner_url = target.ctx.database_url.clone();
    let principal = MaintenancePrincipal::issue(&mut target.conn, &owner_url, &overlay, None)?;
    let responses = match entry {
        VectorClear::Drop => vec![(200, serde_json::json!({"result": true}))],
        VectorClear::Clear | VectorClear::Scheduled => vec![
            (
                200,
                serde_json::json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}),
            ),
            (200, serde_json::json!({"result": {"count": 1}})),
            (200, serde_json::json!({"result": {"operation_id": 1}})),
        ],
    };
    let (qdrant_url, vector_requests) =
        crate::vector::code_symbols::tests::spawn_http_responses(responses);
    let ctx = Context {
        database_url: principal.database_url.clone(),
        project_root: PathBuf::new(),
        falkordb: graph,
        qdrant: Some(crate::config::QdrantConfig {
            url: Some(qdrant_url),
            api_key: None,
        }),
        embedding: None,
        code_vectors: crate::config::CodeVectorSettings::with_vector_dim(Some(3)),
        index_scope: ProjectIndexScope::Single,
        ..target.ctx.clone()
    };
    let format = crate::output::Format::Json;
    let result = match entry {
        VectorClear::Clear => crate::commands::vector::clear_with_mode(&ctx, false, format, false),
        VectorClear::Drop => crate::commands::vector::clear_with_mode(&ctx, true, format, false),
        VectorClear::Scheduled => crate::node::hub::job_maintenance::clear_projections(&ctx),
    };
    assert!(
        result.is_ok(),
        "{entry:?}: clearing vectors must not need an embedding source; \
         missing_embedding_config={}",
        missing_embedding_config(&result)
    );

    let requests = vector_requests
        .join()
        .expect("collect vector store requests");
    let collection = format!("code_symbols_{overlay}");
    let expected = match entry {
        VectorClear::Drop => vec![format!("DELETE /collections/{collection} HTTP/1.1")],
        VectorClear::Clear | VectorClear::Scheduled => vec![
            format!("GET /collections/{collection} HTTP/1.1"),
            format!("POST /collections/{collection}/points/count HTTP/1.1"),
            format!("POST /collections/{collection}/points/delete?wait=true HTTP/1.1"),
        ],
    };
    assert_eq!(
        requests.len(),
        expected.len(),
        "{entry:?}: vector store requests"
    );
    for (request, line) in requests.iter().zip(&expected) {
        assert!(
            request.contains(line.as_str()),
            "{entry:?}: expected {line}, got {}",
            request.lines().next().unwrap_or_default()
        );
    }
    assert!(
        requests.iter().all(|request| !request.contains("embed")),
        "{entry:?}: clearing must issue no embedding request"
    );
    let synced: bool = target
        .conn
        .query_one(
            "SELECT vectors_synced FROM code_indexed_files
             WHERE project_id = $1 AND file_path = 'own.rs'",
            &[&project_id],
        )?
        .get(0);
    assert!(!synced, "{entry:?}: clear must reset the vector sync stamp");
    if let Some(client) = graph_client.as_mut() {
        assert_eq!(
            namespace_node_count(&mut client.0, &overlay)?,
            0,
            "scheduled clear must clear the graph projection"
        );
    }
    Ok(())
}

/// Whether a clear failed on the typed missing embedding source, and nothing else.
fn missing_embedding_config(result: &anyhow::Result<()>) -> bool {
    matches!(
        result.as_ref().err().and_then(|error| {
            error.downcast_ref::<crate::vector::code_symbols::VectorLifecycleError>()
        }),
        Some(crate::vector::code_symbols::VectorLifecycleError::MissingEmbeddingConfig)
    )
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn orphan_graph_reap_removes_only_the_retired_overlay() -> anyhow::Result<()> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(());
    };
    let graph = FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
        graph_name: gobby_test_support::falkor_store::unique_graph_name("gcode_orphan_reap"),
    };
    let mut client = LiveGraph(GraphClient::from_config(
        &graph.connection_config(),
        &graph.graph_name,
    )?);
    let mut overlay = projected_pin_fixture()?;
    let project_id = db::id_param(&overlay.ctx.project_id)?;
    let parent_id = uuid::Uuid::new_v4();
    let live_id = uuid::Uuid::new_v4();
    overlay.conn.execute(
        "DELETE FROM code_indexed_project_states WHERE project_id = $1",
        &[&project_id],
    )?;
    let owner_url = overlay.ctx.database_url.clone();
    let principal =
        MaintenancePrincipal::issue(&mut overlay.conn, &owner_url, &overlay.ctx.project_id, None)?;
    for id in [project_id, parent_id, live_id] {
        client.0.query(
            &format!(
                "CREATE (f:CodeFile {{project: '{id}', path: 'lib.rs'}})
                        -[:DEFINES]->(:CodeSymbol {{project: '{id}', id: 'symbol'}})"
            ),
            None,
        )?;
    }
    let context = Context {
        database_url: principal.database_url.clone(),
        project_root: PathBuf::new(),
        falkordb: Some(graph),
        index_scope: ProjectIndexScope::Single,
        ..overlay.ctx.clone()
    };
    let before: BTreeSet<_> = read_graph_project_ids(&mut client.0)?.into_iter().collect();
    assert_eq!(
        before,
        BTreeSet::from([
            project_id.to_string(),
            parent_id.to_string(),
            live_id.to_string()
        ])
    );

    let now = Instant::now();
    let (result, events) = observe_holds(|| {
        super::clear_orphan_with_deadline(
            &context,
            crate::output::Format::Json,
            super::OrphanGraphDeadlines {
                work: now,
                cleanup: now + Duration::from_secs(15),
            },
        )
    });
    result?;
    assert!(events.is_empty());
    assert_eq!(
        namespace_node_count(&mut client.0, &project_id.to_string())?,
        2
    );

    let (result, _) = observe_holds(|| {
        super::clear_orphan_with_deadline(
            &context,
            crate::output::Format::Json,
            super::OrphanGraphDeadlines {
                work: now + Duration::from_secs(15),
                cleanup: now + Duration::from_secs(30),
            },
        )
    });
    result?;

    let after: BTreeSet<_> = read_graph_project_ids(&mut client.0)?.into_iter().collect();
    assert_eq!(
        after,
        BTreeSet::from([parent_id.to_string(), live_id.to_string()])
    );
    for id in [parent_id, live_id] {
        assert_eq!(namespace_node_count(&mut client.0, &id.to_string())?, 2);
    }
    Ok(())
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn failed_worktree_insert_removes_the_new_parent() -> anyhow::Result<()> {
    let url = crate::test_env::postgres_test_database_url("worktree registration rollback");
    let mut owner = db::connect_readwrite(&url)?;
    let first_parent = uuid::Uuid::new_v4();
    let rejected_parent = uuid::Uuid::new_v4();
    let worktree_path = format!("/tmp/duplicate-worktree-{first_parent}");
    let first =
        RegisteredWorktree::register(&mut owner, &url, &first_parent.to_string(), &worktree_path)?;

    let result = RegisteredWorktree::register(
        &mut owner,
        &url,
        &rejected_parent.to_string(),
        &worktree_path,
    );
    let Err(error) = result else {
        panic!("registration should fail on the duplicate worktree path");
    };
    let rejected_parent_survives: bool = owner
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM projects WHERE id = $1)",
            &[&rejected_parent],
        )?
        .get(0);
    drop(first);
    owner.execute(
        "DELETE FROM projects WHERE id IN ($1, $2)",
        &[&first_parent, &rejected_parent],
    )?;

    assert_eq!(
        error
            .downcast_ref::<postgres::Error>()
            .and_then(postgres::Error::code),
        Some(&postgres::error::SqlState::UNIQUE_VIOLATION),
    );
    assert!(
        !rejected_parent_survives,
        "the parent inserted before the failed worktree insert must be removed"
    );
    Ok(())
}

#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn rebuild_stops_before_the_next_file_when_the_hold_refresh_fails() -> anyhow::Result<()> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(());
    };
    let graph = FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
        graph_name: gobby_test_support::falkor_store::unique_graph_name("gcode_rebuild_hold"),
    };
    let mut live = LiveGraph(GraphClient::from_config(
        &graph.connection_config(),
        &graph.graph_name,
    )?);
    let mut fixture = PinFixture::new()?;
    let project = fixture.ctx.project_id.clone();
    fixture.version(&project, "first.rs", "first-hash", "first")?;
    fixture.version(&project, "second.rs", "second-hash", "second")?;
    fixture.ctx.falkordb = Some(graph);

    let result = crate::graph::code_graph::hold_observer::with_ensure_failure_after(1, || {
        super::rebuild_project_graph(&fixture.ctx)
    });

    let files = live.0.query(
        "MATCH (n:CodeFile {project: $project}) RETURN count(n) AS files",
        Some(std::collections::HashMap::from([(
            "project".to_string(),
            format!("'{project}'"),
        )])),
    )?;
    assert_eq!(
        files[0]["files"].as_i64(),
        Some(1),
        "rebuild must stop before starting the second file's graph work"
    );
    let Err(error) = result else {
        panic!("a rebuild must surface the suspension refresh failure");
    };
    assert!(format!("{error:#}").contains("snapshot suspension heartbeat failed"));
    Ok(())
}

/// Drops the uniquely named graph when the test ends, assertion failures included.
struct LiveGraph(GraphClient);

impl Drop for LiveGraph {
    fn drop(&mut self) {
        if let Err(error) = self.0.delete_graph() {
            eprintln!("could not delete the live graph clear test graph: {error:#}");
        }
    }
}

/// An overlay with one pinned parent file (at the fixture checkout's root) whose pin records a
/// graph projection.
fn projected_pin_fixture() -> anyhow::Result<PinFixture> {
    project_pin(PinFixture::new()?)
}

/// `fixture` with one pinned parent file whose pin records a graph projection.
fn project_pin(mut fixture: PinFixture) -> anyhow::Result<PinFixture> {
    let parent = fixture.parent();
    fixture.version(&parent, "pinned.rs", "pinned-hash", "pinned_fn")?;
    fixture.pin(&parent, "pinned.rs", "pinned-hash")?;
    let overlay = db::id_param(&fixture.ctx.project_id)?;
    fixture.conn.execute(
        "UPDATE code_overlay_pins SET graph_projected = true, graph_attempted_at = now()
         WHERE overlay_project_id = $1",
        &[&overlay],
    )?;
    Ok(fixture)
}

/// `(graph_projected, graph_attempted_at IS NULL)` of every pin of `overlay_project_id`.
fn pin_projection_state(
    conn: &mut postgres::Client,
    overlay_project_id: &str,
) -> anyhow::Result<Vec<(bool, bool)>> {
    let overlay = db::id_param(overlay_project_id)?;
    Ok(conn
        .query(
            "SELECT graph_projected, graph_attempted_at IS NULL FROM code_overlay_pins
             WHERE overlay_project_id = $1 ORDER BY file_path",
            &[&overlay],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// The error chain, with the SQLSTATE and server message `postgres::Error`'s display omits.
fn describe_error(error: &anyhow::Error) -> String {
    let database = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<postgres::Error>())
        .and_then(postgres::Error::as_db_error)
        .map(|db_error| {
            format!(
                " [SQLSTATE {}: {}]",
                db_error.code().code(),
                db_error.message()
            )
        })
        .unwrap_or_default();
    format!("{error:#}{database}")
}

fn namespace_node_count(client: &mut GraphClient, project_id: &str) -> anyhow::Result<i64> {
    let params =
        std::collections::HashMap::from([("project".to_string(), format!("'{project_id}'"))]);
    Ok(client
        .query(
            "MATCH (n {project: $project}) RETURN count(n) AS c",
            Some(params),
        )?
        .first()
        .and_then(|row| row.get("c"))
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(-1))
}

/// A clear run under a binding that claims the overlay, with the `--project-id` context shape (no
/// checkout, a single-project scope), empties the overlay's graph namespace, so every pin of that
/// overlay on this machine must stop claiming a graph projection; another overlay's pins keep
/// theirs.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn graph_clear_resets_overlay_pins() -> anyhow::Result<()> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(());
    };
    let graph = FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
        graph_name: gobby_test_support::falkor_store::unique_graph_name("gcode_clear_pins"),
    };
    let mut live = LiveGraph(GraphClient::from_config(
        &graph.connection_config(),
        &graph.graph_name,
    )?);
    let worktree_path = format!("/tmp/gcode-clear-claim-{}", uuid::Uuid::new_v4().simple());
    let mut target = project_pin(PinFixture::with_overlay_id(path_overlay_id(
        &worktree_path,
    ))?)?;
    let mut other = projected_pin_fixture()?;
    let overlay = target.ctx.project_id.clone();
    let parent = target.parent();
    live.0.query(
        &format!(
            "CREATE (:CodeFile {{project: '{overlay}', path: 'pinned.rs'}})
                    -[:DEFINES {{content_hash: 'pinned-hash'}}]->
                    (:CodeSymbol {{project: '{overlay}', id: 'pinned-symbol'}})"
        ),
        None,
    )?;
    let owner_database_url = target.ctx.database_url.clone();
    let _worktree = RegisteredWorktree::register(
        &mut target.conn,
        &owner_database_url,
        &parent,
        &worktree_path,
    )?;
    let principal = MaintenancePrincipal::issue(
        &mut target.conn,
        &owner_database_url,
        &parent,
        Some(&overlay),
    )?;
    // The shape `Context::resolve_for_project_id_with_services` gives `--project-id`, connected
    // as the managed role of a binding that claims the overlay.
    let ctx = Context {
        database_url: principal.database_url.clone(),
        project_root: PathBuf::new(),
        falkordb: Some(graph.clone()),
        index_scope: ProjectIndexScope::Single,
        ..target.ctx.clone()
    };

    let (result, events) = observe_holds(|| clear_project_graph(&ctx));

    let output = result?;
    assert_eq!(
        events,
        vec![HoldEvent::Acquired, HoldEvent::Released],
        "the clear takes one snapshot hold for its run"
    );
    assert_eq!(
        namespace_node_count(&mut live.0, &overlay)?,
        0,
        "the clear empties the overlay's graph namespace: {output:?}"
    );
    let other_overlay = other.ctx.project_id.clone();
    assert_eq!(
        pin_projection_state(&mut other.conn, &other_overlay)?,
        vec![(true, false)],
        "another overlay's pin keeps its recorded graph projection"
    );
    assert_eq!(
        pin_projection_state(&mut target.conn, &overlay)?,
        vec![(false, true)],
        "the cleared overlay's pin is reset to unprojected with no attempt recorded, so the \
         pending-pin worker projects it again"
    );
    Ok(())
}

/// The orphan sweep clears a dead overlay under a maintenance grant issued for the overlay's own
/// id with no overlay claim. Row-level security gives that session no authority to rewrite a pin
/// whose source is another project, so the clear must not depend on rewriting the overlay's pins:
/// it succeeds and empties the namespace, and the pin rows stay for the daemon's sweep to delete.
#[test]
#[cfg_attr(not(gcode_postgres_tests), ignore = "requires PostgreSQL")]
#[serial_test::serial(serial_db)]
fn graph_clear_of_overlay_with_pins_succeeds_under_maintenance_grant_without_overlay_claim()
-> anyhow::Result<()> {
    let Some(store) = gobby_test_support::falkor_store::isolated_falkor()? else {
        return Ok(());
    };
    let graph = FalkorConfig {
        host: store.host,
        port: store.port,
        password: Some(store.password),
        graph_name: gobby_test_support::falkor_store::unique_graph_name("gcode_clear_mnt"),
    };
    let mut live = LiveGraph(GraphClient::from_config(
        &graph.connection_config(),
        &graph.graph_name,
    )?);
    let mut target = projected_pin_fixture()?;
    let overlay = target.ctx.project_id.clone();
    live.0.query(
        &format!(
            "CREATE (:CodeFile {{project: '{overlay}', path: 'pinned.rs'}})
                    -[:DEFINES {{content_hash: 'pinned-hash'}}]->
                    (:CodeSymbol {{project: '{overlay}', id: 'pinned-symbol'}})"
        ),
        None,
    )?;
    let owner_database_url = target.ctx.database_url.clone();
    let principal =
        MaintenancePrincipal::issue(&mut target.conn, &owner_database_url, &overlay, None)?;
    // The shape `Context::resolve_for_project_id_with_services` gives `--project-id`, connected
    // as the managed role the maintenance grant carries.
    let ctx = Context {
        database_url: principal.database_url.clone(),
        project_root: PathBuf::new(),
        falkordb: Some(graph.clone()),
        index_scope: ProjectIndexScope::Single,
        ..target.ctx.clone()
    };

    let (result, events) = observe_holds(|| clear_project_graph(&ctx));

    let outcome = result.map_err(|error| describe_error(&error));
    assert!(
        outcome.is_ok(),
        "a graph clear of an overlay that has pins succeeds under the overlay's maintenance \
         grant with no overlay claim: {outcome:?}"
    );
    assert_eq!(
        events,
        vec![HoldEvent::Acquired, HoldEvent::Released],
        "the clear takes one snapshot hold for its run"
    );
    assert_eq!(
        namespace_node_count(&mut live.0, &overlay)?,
        0,
        "the clear empties the dead overlay's graph namespace"
    );
    assert_eq!(
        pin_projection_state(&mut target.conn, &overlay)?,
        vec![(true, false)],
        "a session without the overlay's claim leaves its pin rows untouched"
    );
    Ok(())
}
