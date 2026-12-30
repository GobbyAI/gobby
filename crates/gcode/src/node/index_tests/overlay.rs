use super::{FIXTURE_PATHS, Harness, Project, final_batch, route_error};
use crate::db;
use crate::index::hasher::content_hash;
use crate::index::indexer::{IndexOptions, index_files};
use crate::node::hub::{HubScope, apply_index, plan_index};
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
    let local = h.unregistered("local-overlay");
    let split = h.unregistered("split-overlay");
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
    let overlay = h.unregistered("overlay-with-unindexed-base");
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

fn overlay_scope(h: &Harness, parent: &Project, overlay: &Project) -> (HubScope, NodeScope) {
    let mut hub = h.hub(parent);
    hub.overlay_project_id = Some(overlay.id.clone());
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
