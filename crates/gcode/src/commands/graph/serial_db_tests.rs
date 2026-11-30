//! Graph lifecycle commands against the PostgreSQL test hub and the isolated graph store
//! (`gobby_test_support::falkor_store`). The snapshot hold is observed, never taken, so the
//! store's save schedule is not touched. Skipped when `GOBBY_TEST_FALKOR_PASSWORD` is unset.

use std::path::PathBuf;

use super::clear_project_graph;
use crate::config::{Context, FalkorConfig, ProjectIndexScope};
use crate::db;
use crate::graph::code_graph::hold_observer::{HoldEvent, observe_holds};
use crate::visibility::pin_fixture::PinFixture;
use gobby_core::falkor::GraphClient;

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

/// A maintenance principal issued through the production issuance function for one project,
/// with or without an overlay claim. Without one it is the grant the daemon's orphan sweep
/// launches `gcode graph clear --project-id` under. Revoked on drop.
struct MaintenancePrincipal {
    database_url: String,
    owner_database_url: String,
    execution_id: uuid::Uuid,
}

impl MaintenancePrincipal {
    fn issue(
        owner: &mut postgres::Client,
        owner_database_url: &str,
        project_id: &str,
        overlay_claim: Option<&str>,
    ) -> anyhow::Result<Self> {
        let machine_id = db::id_param(&gobby_core::machine::read_local_machine_id()?)?;
        let project_id = db::id_param(project_id)?;
        let overlay_claim = overlay_claim.map(db::id_param).transpose()?;
        let execution_id = uuid::Uuid::new_v4();
        let password = format!("gobby-clear-mnt-{}", uuid::Uuid::new_v4().simple());
        let role_name: String = owner
            .query_one(
                "SELECT role_name::TEXT FROM gobby_agent_auth.issue_maintenance_principal(
                     $1, $2, $3, clock_timestamp() + INTERVAL '10 minutes', $4, $5)",
                &[
                    &execution_id,
                    &project_id,
                    &machine_id,
                    &password,
                    &overlay_claim,
                ],
            )?
            .get(0);
        Ok(Self {
            database_url: crate::test_env::database_url_as_role(
                owner_database_url,
                &role_name,
                &password,
            ),
            owner_database_url: owner_database_url.to_string(),
            execution_id,
        })
    }
}

impl Drop for MaintenancePrincipal {
    fn drop(&mut self) {
        match db::connect_readwrite(&self.owner_database_url) {
            Ok(mut owner) => {
                if let Err(error) = owner.query_opt(
                    "SELECT gobby_agent_auth.revoke_principal($1, 1)",
                    &[&self.execution_id],
                ) {
                    eprintln!("could not revoke the graph clear test principal: {error}");
                }
            }
            Err(error) => {
                eprintln!("could not connect to revoke the graph clear test principal: {error:#}");
            }
        }
    }
}

/// The overlay identity of a worktree path that does not exist on disk: the same derivation as
/// `gobby_agent_auth.code_index_project_id`, so a binding issued for it can claim it.
fn path_overlay_id(worktree_path: &str) -> String {
    uuid::Uuid::new_v5(
        &crate::models::CODE_INDEX_UUID_NAMESPACE,
        worktree_path.as_bytes(),
    )
    .to_string()
}

/// A `projects` row for `parent_id` and a worktree of it at `worktree_path` on this machine, so
/// the issuance function admits the worktree's overlay as a claim. Deleted on drop.
struct RegisteredWorktree {
    owner_database_url: String,
    worktree_id: uuid::Uuid,
    parent_id: uuid::Uuid,
}

impl RegisteredWorktree {
    fn register(
        owner: &mut postgres::Client,
        owner_database_url: &str,
        parent_id: &str,
        worktree_path: &str,
    ) -> anyhow::Result<Self> {
        let machine_id = db::id_param(&gobby_core::machine::read_local_machine_id()?)?;
        let parent_id = db::id_param(parent_id)?;
        let worktree_id = uuid::Uuid::new_v4();
        let registered = Self {
            owner_database_url: owner_database_url.to_string(),
            worktree_id,
            parent_id,
        };
        owner.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&parent_id, &format!("gcode-clear-claim-{parent_id}")],
        )?;
        owner.execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path)
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &worktree_id,
                &parent_id,
                &machine_id,
                &format!("gcode-clear-claim-{worktree_id}"),
                &worktree_path,
            ],
        )?;
        Ok(registered)
    }
}

impl Drop for RegisteredWorktree {
    fn drop(&mut self) {
        match db::connect_readwrite(&self.owner_database_url) {
            Ok(mut owner) => {
                for (statement, id) in [
                    ("DELETE FROM worktrees WHERE id = $1", self.worktree_id),
                    ("DELETE FROM projects WHERE id = $1", self.parent_id),
                ] {
                    if let Err(error) = owner.execute(statement, &[&id]) {
                        eprintln!("could not remove the graph clear test registration: {error}");
                    }
                }
            }
            Err(error) => {
                eprintln!(
                    "could not connect to remove the graph clear test registration: {error:#}"
                );
            }
        }
    }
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
