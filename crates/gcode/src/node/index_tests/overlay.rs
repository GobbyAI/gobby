use super::{FIXTURE_PATHS, Harness, Project, final_batch, route_error};
use crate::db;
use crate::index::hasher::content_hash;
use crate::index::indexer::{IndexOptions, index_files};
use crate::node::hub::{HubScope, OverlayIndexRoots, apply_index, plan_index};
use crate::node::split::parse_facts;
use crate::node::{FileHash, IndexApplyRequest, IndexPlanRequest, IndexPlanResponse, NodeScope};
use crate::visibility::TOMBSTONE_LANGUAGE;

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_plan_and_apply_match_a_local_index() -> anyhow::Result<()> {
    let mut h = Harness::new()?;
    let parent = h.register("overlay-base")?;
    let local = new_overlay(&mut h, "local-overlay");
    let split = new_overlay(&mut h, "split-overlay");
    let (local_hub, local_scope) = overlay_scope(&h, &parent, &local);
    let (split_hub, split_scope) = overlay_scope(&h, &parent, &split);

    index_files(
        parent.request(true),
        &h.ctx(&parent),
        IndexOptions::default(),
    )?;
    let parent_rows = h.rows(&parent)?;
    for overlay in [&local, &split] {
        overlay.write("src/lib.rs", "pub fn overlay_only() -> u8 { 2 }\n");
        std::fs::remove_file(overlay.root.path().join("src/util.rs"))?;
        pin_parent_files(&mut h, &parent, overlay)?;
    }

    index_files(
        local.request(true),
        &local_hub.context(&local_scope).map_err(route_error)?,
        IndexOptions::default(),
    )?;
    let files = [FileHash {
        path: "src/lib.rs".into(),
        content_hash: content_hash(&std::fs::read(split.root.path().join("src/lib.rs"))?),
        git_blob: None,
    }];
    let plan = overlay_plan(&split_hub, &split_scope, &files)?;
    assert_eq!(plan.parent_indexed, Some(true));
    assert_eq!(plan.parse, ["src/lib.rs"]);
    apply_overlay(&split_hub, split_scope, &split, &files, &plan)?;

    let rows = h.rows(&split)?;
    assert_eq!(rows, h.rows(&local)?);
    let tombstone = format!("src/util.rs|{TOMBSTONE_LANGUAGE}|");
    assert!(rows.files.iter().any(|row| row.starts_with(&tombstone)));
    assert!(rows.symbols.iter().any(|row| row.contains("overlay_only")));
    assert_eq!(h.rows(&parent)?, parent_rows);
    Ok(())
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_plan_reports_a_missing_parent() -> anyhow::Result<()> {
    let mut h = Harness::new()?;
    let parent = h.register("unindexed-overlay-base")?;
    let overlay = new_overlay(&mut h, "overlay-with-unindexed-base");
    overlay.write("src/lib.rs", "pub fn overlay_only() -> u8 { 2 }\n");
    let (hub, scope) = overlay_scope(&h, &parent, &overlay);
    let overlay_files = overlay.hashes();

    assert_eq!(
        overlay_plan(&hub, &scope, &overlay_files)?.parent_indexed,
        Some(false)
    );
    assert!(h.rows(&parent)?.states.is_empty());

    let files = parent.hashes();
    let plan = h.plan(&parent, true, &files)?;
    let facts = parse_facts(&h.ctx(&parent), &parent.request(true), &plan.parse)?;
    let result = h.apply(&parent, true, facts, Some(final_batch(&files, &plan.parse)))?;
    assert!(result.outcome.is_some());
    assert_eq!(h.rows(&parent)?.states.len(), FIXTURE_PATHS.len());

    let plan = overlay_plan(&hub, &scope, &overlay_files)?;
    assert_eq!(plan.parent_indexed, Some(true));
    apply_overlay(&hub, scope, &overlay, &overlay_files, &plan)?;
    assert!(
        h.rows(&overlay)?
            .symbols
            .iter()
            .any(|row| row.contains("overlay_only"))
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_final_batch_inherits_a_new_matching_pin() -> anyhow::Result<()> {
    let (mut h, parent, overlay, hub, scope) = indexed_parent_and_overlay()?;
    let changed = "pub fn now_inherited() -> u8 { 3 }\n";
    overlay.write("src/lib.rs", changed);
    let mut batch = send_overlay_partial(&hub, &scope, &overlay, "src/lib.rs")?;
    assert!(
        h.rows(&overlay)?
            .states
            .iter()
            .any(|row| row.starts_with("src/lib.rs|"))
    );

    parent.write("src/lib.rs", changed);
    index_files(
        parent.request(true),
        &h.ctx(&parent),
        IndexOptions::default(),
    )?;
    h.conn.execute(
        "DELETE FROM code_overlay_pins WHERE machine_id = $1 AND overlay_project_id = $2",
        &[&db::id_param(&h.machine_id)?, &db::id_param(&overlay.id)?],
    )?;
    pin_parent_files(&mut h, &parent, &overlay)?;
    batch.present = overlay.hashes();
    let result = apply_index(
        &hub,
        IndexApplyRequest {
            scope,
            full: true,
            path_filter: None,
            files: Vec::new(),
            final_batch: Some(batch),
        },
    )
    .map_err(route_error)?;

    assert!(result.outcome.is_some());
    assert!(
        h.rows(&overlay)?.states.is_empty(),
        "matching pinned content must be inherited"
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_final_batch_tombstones_a_file_removed_after_a_partial_write() -> anyhow::Result<()> {
    let (mut h, _parent, overlay, hub, scope) = indexed_parent_and_overlay()?;
    overlay.write("src/util.rs", "pub fn temporary_overlay_util() {}\n");
    let mut batch = send_overlay_partial(&hub, &scope, &overlay, "src/util.rs")?;
    batch.present.retain(|file| file.path != "src/util.rs");
    batch.indexed_paths.clear();
    std::fs::remove_file(overlay.root.path().join("src/util.rs"))?;
    let result = apply_index(
        &hub,
        IndexApplyRequest {
            scope,
            full: true,
            path_filter: None,
            files: Vec::new(),
            final_batch: Some(batch),
        },
    )
    .map_err(route_error)?;

    assert_eq!(
        result
            .outcome
            .expect("completed overlay")
            .tombstones_indexed,
        1
    );
    let tombstone = format!("src/util.rs|{TOMBSTONE_LANGUAGE}|");
    assert!(
        h.rows(&overlay)?
            .files
            .iter()
            .any(|row| row.starts_with(&tombstone))
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_selector_removal_preserves_cleanup_until_finalization() -> anyhow::Result<()> {
    let (mut h, _parent, overlay, hub, scope) = indexed_parent_and_overlay()?;
    let path = "src/lib.rs";
    overlay.write(path, "pub fn temporary_overlay_lib() {}\n");
    let mut batch = send_overlay_partial(&hub, &scope, &overlay, path)?;
    std::fs::remove_file(overlay.root.path().join(path))?;
    let removed = crate::node::ParsedFileFacts {
        path: path.to_owned(),
        facts: crate::node::FileFacts::Absent,
    };
    let partial = apply_index(
        &hub,
        IndexApplyRequest {
            scope: scope.clone(),
            full: true,
            path_filter: None,
            files: vec![removed.clone()],
            final_batch: None,
        },
    )
    .map_err(route_error)?;
    assert!(partial.outcome.is_none());
    let tombstone = format!("{path}|{TOMBSTONE_LANGUAGE}|");
    assert!(
        !h.rows(&overlay)?
            .files
            .iter()
            .any(|row| row.starts_with(&tombstone))
    );

    batch.present.retain(|file| file.path != path);
    batch.indexed_paths.clear();
    batch.prior.get_or_insert_default().insert(
        path.to_owned(),
        crate::node::FileApplyOutcome {
            retain_state: true,
            tombstones_indexed: 50,
            ..Default::default()
        },
    );
    let response = apply_index(
        &hub,
        IndexApplyRequest {
            scope,
            full: true,
            path_filter: None,
            files: vec![removed],
            final_batch: Some(batch),
        },
    )
    .map_err(route_error)?;
    let outcome = response.outcome.expect("completed overlay");
    assert_eq!(outcome.deselected_paths, [path]);
    assert_eq!(outcome.tombstones_indexed, 1);
    assert!(
        h.rows(&overlay)?
            .files
            .iter()
            .any(|row| row.starts_with(&tombstone))
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_final_batch_accepts_a_present_file_that_declined_parsing() -> anyhow::Result<()> {
    let (mut h, _parent, overlay, hub, scope) = indexed_parent_and_overlay()?;
    let path = "src/lib.rs";
    overlay.write(path, "pub fn previously_indexed() {}\n");
    let batch = send_overlay_partial(&hub, &scope, &overlay, path)?;

    let response = apply_index(
        &hub,
        IndexApplyRequest {
            scope,
            full: true,
            path_filter: None,
            files: vec![crate::node::ParsedFileFacts {
                path: path.to_owned(),
                facts: crate::node::FileFacts::Removed,
            }],
            final_batch: Some(batch),
        },
    )
    .map_err(route_error)?;

    assert!(overlay.root.path().join(path).is_file());
    assert!(response.reparse.is_empty());
    let outcome = response.outcome.expect("completed overlay");
    assert_eq!(outcome.deselected_paths, [path]);
    assert_eq!(outcome.tombstones_indexed, 1);
    assert!(outcome.indexed_file_paths.is_empty());
    let tombstone = format!("{path}|{TOMBSTONE_LANGUAGE}|");
    assert!(
        h.rows(&overlay)?
            .files
            .iter()
            .any(|row| row.starts_with(&tombstone))
    );
    Ok(())
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_refuses_a_following_batch_after_its_parent_registration_is_removed() -> anyhow::Result<()>
{
    let (mut h, parent, overlay, hub, scope) = indexed_parent_and_overlay()?;
    overlay.write("src/lib.rs", "pub fn already_written() {}\n");
    send_overlay_partial(&hub, &scope, &overlay, "src/lib.rs")?;
    let original = h.rows(&overlay)?;

    let lease = db::IndexLease::for_overlay_parent(db::OverlayParentRegistration {
        machine_id: db::id_param(&h.machine_id)?,
        project_id: db::id_param(&parent.id)?,
        root: parent.root.path().to_string_lossy().into_owned(),
    });
    lease.admit(&mut h.conn)?;
    h.conn.execute(
        "DELETE FROM project_checkouts WHERE machine_id = $1 AND project_id = $2",
        &[&db::id_param(&h.machine_id)?, &db::id_param(&parent.id)?],
    )?;
    let mut write_called = false;
    let denied = db::write_index(&mut h.conn, Some(&lease), |_| {
        write_called = true;
        Ok(())
    })
    .expect_err("the same lease must refuse admission to a later write transaction");
    assert!(denied.is::<db::OverlayParentUnregistered>());
    assert!(!write_called);
    overlay.write("src/util.rs", "pub fn must_not_be_written() {}\n");
    let paths = ["src/util.rs".to_owned()];
    let ctx = hub.context(&scope).map_err(route_error)?;
    let files = parse_facts(&ctx, &overlay.request(true), &paths)?;
    let error = apply_index(
        &hub,
        IndexApplyRequest {
            scope,
            full: true,
            path_filter: None,
            files,
            final_batch: Some(final_batch(&overlay.hashes(), &paths)),
        },
    )
    .expect_err("a revoked checkout must refuse the next batch");
    assert_eq!(error.code, "claims_mismatch");
    assert_eq!(h.rows(&overlay)?, original);
    Ok(())
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_filtered_final_batch_tombstones_only_in_scope() -> anyhow::Result<()> {
    let (mut h, _parent, overlay, hub, scope) = indexed_parent_and_overlay()?;
    for path in FIXTURE_PATHS {
        std::fs::remove_file(overlay.root.path().join(path))?;
    }
    let result = apply_index(
        &hub,
        IndexApplyRequest {
            scope,
            full: true,
            path_filter: Some("src/util.rs".into()),
            files: Vec::new(),
            final_batch: Some(final_batch(&[], &[])),
        },
    )
    .map_err(route_error)?;

    assert_eq!(
        result
            .outcome
            .expect("completed overlay")
            .tombstones_indexed,
        1
    );
    let tombstone = format!("src/util.rs|{TOMBSTONE_LANGUAGE}|");
    let rows = h.rows(&overlay)?;
    assert_eq!(rows.states.len(), 1);
    assert!(rows.files.iter().any(|row| row.starts_with(&tombstone)));
    Ok(())
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires the PostgreSQL test database"
)]
#[serial_test::serial(serial_db)]
fn overlay_rejects_mismatched_facts_before_writing_any_selector() -> anyhow::Result<()> {
    let (mut h, _parent, overlay, hub, scope) = indexed_parent_and_overlay()?;
    let present = overlay.hashes();
    overlay.write("src/lib.rs", "pub fn changed_after_hashing() {}\n");
    let paths = ["src/lib.rs".to_owned()];
    let ctx = hub.context(&scope).map_err(route_error)?;
    let files = parse_facts(&ctx, &overlay.request(true), &paths)?;

    let error = apply_index(
        &hub,
        IndexApplyRequest {
            scope,
            full: true,
            path_filter: None,
            files,
            final_batch: Some(final_batch(&present, &paths)),
        },
    )
    .expect_err("mismatched contents must be refused before apply");

    assert_eq!(error.code, "invalid_index_batch");
    assert!(h.rows(&overlay)?.states.is_empty());
    Ok(())
}

fn indexed_parent_and_overlay() -> anyhow::Result<(Harness, Project, Project, HubScope, NodeScope)>
{
    let mut h = Harness::new()?;
    let parent = h.register("batch-overlay-base")?;
    let overlay = new_overlay(&mut h, "batch-overlay");
    index_files(
        parent.request(true),
        &h.ctx(&parent),
        IndexOptions::default(),
    )?;
    pin_parent_files(&mut h, &parent, &overlay)?;
    let (hub, scope) = overlay_scope(&h, &parent, &overlay);
    Ok((h, parent, overlay, hub, scope))
}

fn send_overlay_partial(
    hub: &HubScope,
    scope: &NodeScope,
    overlay: &Project,
    path: &str,
) -> anyhow::Result<crate::node::FinalBatch> {
    let paths = [path.to_string()];
    let ctx = hub.context(scope).map_err(route_error)?;
    let result = apply_index(
        hub,
        IndexApplyRequest {
            scope: scope.clone(),
            full: true,
            path_filter: None,
            files: parse_facts(&ctx, &overlay.request(true), &paths)?,
            final_batch: None,
        },
    )
    .map_err(route_error)?;
    let mut batch = final_batch(&overlay.hashes(), &paths);
    batch.prior = result.partial;
    Ok(batch)
}

fn new_overlay(h: &mut Harness, label: &str) -> Project {
    let mut project = h.unregistered(label);
    project.id = gobby_core::project::code_index_id_for_canonical_root(project.root.path());
    h.projects.push(project.id.clone());
    project
}

fn overlay_scope(h: &Harness, parent: &Project, overlay: &Project) -> (HubScope, NodeScope) {
    let mut hub = h.hub(parent);
    hub.overlay_project_id = Some(overlay.id.clone());
    hub.overlay_index_roots = Some(OverlayIndexRoots {
        overlay: overlay.root.path().to_path_buf(),
        parent: parent.root.path().to_path_buf(),
        max_request_bytes: std::num::NonZeroUsize::new(64 * 1024)
            .expect("positive test wire limit"),
    });
    let mut scope = Harness::node_scope(overlay);
    scope.parent_root = Some(parent.root.path().to_string_lossy().into_owned());
    (hub, scope)
}

fn overlay_plan(
    hub: &HubScope,
    scope: &NodeScope,
    files: &[FileHash],
) -> anyhow::Result<IndexPlanResponse> {
    plan_index(
        hub,
        IndexPlanRequest {
            scope: scope.clone(),
            full: true,
            path_filter: None,
            files: files.to_vec(),
        },
    )
    .map_err(route_error)
}

fn apply_overlay(
    hub: &HubScope,
    scope: NodeScope,
    overlay: &Project,
    files: &[FileHash],
    plan: &IndexPlanResponse,
) -> anyhow::Result<()> {
    let ctx = hub.context(&scope).map_err(route_error)?;
    let facts = parse_facts(&ctx, &overlay.request(true), &plan.parse)?;
    let response = apply_index(
        hub,
        IndexApplyRequest {
            scope,
            full: true,
            path_filter: None,
            files: facts,
            final_batch: Some(final_batch(files, &plan.parse)),
        },
    )
    .map_err(route_error)?;
    anyhow::ensure!(
        response.reparse.is_empty() && response.outcome.is_some(),
        "overlay apply did not finish"
    );
    Ok(())
}

fn pin_parent_files(h: &mut Harness, parent: &Project, overlay: &Project) -> anyhow::Result<()> {
    let machine = db::id_param(&h.machine_id)?;
    let parent = db::id_param(&parent.id)?;
    let overlay = db::id_param(&overlay.id)?;
    h.conn.execute(
        "INSERT INTO code_overlay_pins
            (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
         SELECT machine_id, $3, file_path, project_id, content_hash
         FROM code_indexed_file_states WHERE machine_id = $1 AND project_id = $2",
        &[&machine, &parent, &overlay],
    )?;
    Ok(())
}
