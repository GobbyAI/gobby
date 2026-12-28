use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::super::overlay::{
    IndexedFileState, OverlayReconcileAction, explicit_overlay_file_maps, overlay_reconcile_action,
    overlay_reconcile_candidates, write_tombstone,
};
use super::super::types::IndexRequest;
use super::super::{IndexOptions, index_files};
use super::fixtures::{git, git_output, write_file, write_isolation_marker};
use super::serial_db::{
    SummaryPreservationCleanup, cleanup_summary_preservation_project,
    connect_summary_preservation_test_db, machine_context, seed_primary_checkout, test_symbol,
    test_uuid_param, unique_test_uuid, write_postgres_parsed_file_facts_with_root,
};
use crate::commands::pin::{PinSource, apply_pin};
use crate::config::{CodeVectorSettings, Context, ProjectIndexScope};
use crate::db;
use crate::index::hasher;
use crate::visibility;

/// Deletes the pins and rows a reconciliation test wrote. Pins reference the
/// parent's content versions, so they go before the projects they point at.
fn clean_overlay_projects(database_url: &str, overlay: &str, parent: &str) -> anyhow::Result<()> {
    let mut conn = db::connect_readwrite(database_url)?;
    for project in [overlay, parent] {
        conn.execute(
            "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1 OR source_project_id = $1",
            &[&db::id_param(project)?],
        )?;
        cleanup_summary_preservation_project(&mut conn, project)?;
    }
    Ok(())
}

struct OverlayRowsCleanup {
    database_url: String,
    overlay: String,
    parent: String,
}

impl Drop for OverlayRowsCleanup {
    fn drop(&mut self) {
        let _ = clean_overlay_projects(&self.database_url, &self.overlay, &self.parent);
    }
}

/// Writes `source` into the parent checkout, indexes it as the parent's current
/// version of `rel`, and returns that content hash.
fn index_parent_version(
    conn: &mut postgres::Client,
    parent: &str,
    root: &Path,
    rel: &str,
    source: &[u8],
    name: &str,
) -> String {
    write_file(root, rel, source);
    let hash = hasher::file_content_hash(&root.join(rel)).expect("hash parent version");
    write_postgres_parsed_file_facts_with_root(
        conn,
        parent,
        root,
        rel,
        &hash,
        source,
        vec![test_symbol(parent, rel, &hash, name, 7, &hash)],
    );
    hash
}

const UNPINNED_FILE: &str = "src/lib.rs";
const UNPINNED_SYMBOL: &str = "present_before_pin";

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn project_read_indexes_unchanged_paths_missing_from_pins() {
    use crate::freshness::FreshnessStatus;

    let marker_only = search_after_incomplete_pin_inventory(false);
    let retired_pin = search_after_incomplete_pin_inventory(true);
    assert_eq!(
        (marker_only, retired_pin),
        (
            (FreshnessStatus::Checked, true),
            (FreshnessStatus::Checked, true)
        ),
        "marker-only and partial pin inventories must both serve the unchanged symbol"
    );
}

fn search_after_incomplete_pin_inventory(
    retire_pin: bool,
) -> (crate::freshness::FreshnessStatus, bool) {
    use crate::freshness::{FreshnessScope, ensure_fresh};
    use crate::search::fts::search_symbols_exact_first_visible;

    with_incomplete_pin_inventory(retire_pin, |conn, ctx| {
        let status =
            ensure_fresh(ctx, FreshnessScope::ProjectRead).expect("refresh for symbol search");
        let hits =
            search_symbols_exact_first_visible(conn, UNPINNED_SYMBOL, ctx, None, None, &[], 10)
                .expect("search the refreshed overlay");
        let found = hits
            .iter()
            .any(|hit| hit.file_path == UNPINNED_FILE && hit.name == UNPINNED_SYMBOL);

        let absent = search_symbols_exact_first_visible(
            conn,
            "xyzzy_no_such_symbol",
            ctx,
            None,
            None,
            &[],
            10,
        )
        .expect("search a complete overlay for an unknown name");
        assert!(absent.is_empty());
        (status, found)
    })
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn expired_cold_overlay_refresh_skips_candidate_preparation() {
    with_incomplete_pin_inventory(false, |conn, ctx| {
        let watermark = overlay_read_watermark(conn, ctx);
        let outcome = crate::index::api::index_files_for_freshness(
            incremental_request(&ctx.project_root),
            ctx,
            IndexOptions {
                deadline: Some(std::time::Instant::now()),
                overlay_stale_paths: &[UNPINNED_FILE.to_string()],
                ..IndexOptions::default()
            },
        )
        .expect("finish an expired overlay refresh");
        assert_eq!(outcome.indexed_files, 0, "no file should be indexed");
        assert!(
            visibility::visible_tree(conn, ctx)
                .expect("read overlay tree")
                .is_empty()
        );
        assert_eq!(
            outcome.scanned_files, 0,
            "expired refresh must stop before routing candidates or reading snapshots"
        );
        assert_eq!(overlay_read_watermark(conn, ctx), watermark);
    });
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn cold_overlay_index_refuses_superseded_and_revoked_leases() {
    use gobby_core::write_fence::{WriteFence, sync::GuardedError};

    use super::super::overlay::index_overlay_files;

    with_incomplete_pin_inventory(false, |conn, ctx| {
        let mut ctx = ctx.clone();
        let project_id = test_uuid_param(&ctx.project_id);
        let request = incremental_request(&ctx.project_root);
        let stale_paths = [UNPINNED_FILE.to_string()];
        let mut options = IndexOptions {
            overlay_stale_paths: &stale_paths,
            ..IndexOptions::default()
        };
        let token = "c004488b859e493a";
        conn.batch_execute(
            "CREATE TEMP TABLE deployment_runtime (deployment_token text, fencing_epoch bigint)",
        )
        .expect("isolate deployment state on the indexer connection");
        conn.execute("INSERT INTO deployment_runtime VALUES ($1, 2)", &[&token])
            .expect("install the successor epoch");

        for (epoch, active) in [(1, true), (2, false)] {
            ctx.index_lease = Some(db::IndexLease::new(
                WriteFence::new(token, epoch),
                move || active,
            ));
            let error = index_overlay_files(conn, &request, &ctx, &mut options)
                .expect_err("the overlay indexer must refuse a stale lease");
            if active {
                assert!(
                    matches!(
                        error.downcast_ref::<GuardedError>(),
                        Some(GuardedError::Stale(_))
                    ),
                    "the superseded epoch must hit the deployment fence: {error:#}"
                );
            } else {
                assert_eq!(
                    error.to_string(),
                    "lost lease",
                    "the revoked lease must be refused"
                );
            }
            let row = conn
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM code_indexed_projects WHERE id = $1),
                            EXISTS (SELECT 1 FROM code_indexed_project_states WHERE project_id = $1),
                            EXISTS (SELECT 1 FROM code_indexed_files WHERE project_id = $1),
                            EXISTS (SELECT 1 FROM code_indexed_file_states WHERE project_id = $1)",
                    &[&project_id],
                )
                .expect("read overlay seed, file versions and selectors after refusal");
            let has_seed: bool = row.get(0);
            let has_project_state: bool = row.get(1);
            let has_file: bool = row.get(2);
            let has_selector: bool = row.get(3);
            assert!(!has_seed, "epoch {epoch} wrote the project seed");
            assert!(!has_project_state, "epoch {epoch} wrote the project state");
            assert!(!has_file, "epoch {epoch} wrote an indexed file");
            assert!(!has_selector, "epoch {epoch} wrote a file selector");
        }

        ctx.index_lease = Some(db::IndexLease::new(WriteFence::new(token, 2), || true));
        let outcome = index_overlay_files(conn, &request, &ctx, &mut options)
            .expect("the live lease must index the marker-only overlay");
        assert!(outcome.indexed_file_paths.contains(&stale_paths[0]));
        let seeded: bool = conn
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM code_indexed_projects WHERE id = $1)",
                &[&project_id],
            )
            .expect("read the project seed written by the live lease")
            .get(0);
        assert!(seeded, "the live lease must write the overlay project seed");
    });
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn project_read_defers_large_cold_overlay_with_warning() {
    use crate::freshness::{
        FOREGROUND_STALE_BUDGET, FreshnessScope, FreshnessStatus, ensure_fresh,
    };

    with_incomplete_pin_inventory(false, |conn, ctx| {
        let watermark = overlay_read_watermark(conn, ctx);
        for file in 0..FOREGROUND_STALE_BUDGET {
            write_file(
                &ctx.project_root,
                &format!("src/extra_{file}.rs"),
                b"pub fn extra() {}\n",
            );
        }
        let status = ensure_fresh(ctx, FreshnessScope::ProjectRead).expect("check cold overlay");
        assert!(
            matches!(status, FreshnessStatus::Deferred(behind) if behind > FOREGROUND_STALE_BUDGET),
            "expected the cold overlay to defer instead of starting an oversized refresh, got {status:?}"
        );
        assert!(status.deferred_warning().is_some());
        assert!(
            visibility::visible_tree(conn, ctx)
                .expect("read overlay tree")
                .is_empty()
        );
        assert_eq!(overlay_read_watermark(conn, ctx), watermark);
        assert!(run_ordinary_overlay_index(conn, ctx));
    });
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn project_read_defers_scan_only_repair_in_large_warm_overlay() {
    use crate::freshness::{
        FOREGROUND_STALE_BUDGET, FreshnessScope, FreshnessStatus, ensure_fresh, stale_served_paths,
    };

    with_incomplete_pin_inventory(true, |conn, ctx| {
        let mut request = incremental_request(&ctx.project_root);
        for file in 0..FOREGROUND_STALE_BUDGET {
            let path = format!("src/provider_{file}.rs");
            write_file(&ctx.project_root, &path, b"pub fn provider() {}\n");
            request.explicit_files.push(ctx.project_root.join(path));
        }
        let seeded = index_files(request, ctx, IndexOptions::default()).expect("index providers");
        assert_eq!(seeded.indexed_files, FOREGROUND_STALE_BUDGET);
        assert_eq!(
            stale_served_paths(conn, ctx, None).expect("scan warm overlay"),
            vec![UNPINNED_FILE.to_string()],
            "the retired pin is the only stale path"
        );
        let watermark = overlay_read_watermark(conn, ctx);
        let status = ensure_fresh(ctx, FreshnessScope::ProjectRead).expect("check warm overlay");
        assert_eq!(status, FreshnessStatus::Deferred(1));
        assert!(status.deferred_warning().is_some());
        assert_eq!(overlay_read_watermark(conn, ctx), watermark);
        assert_eq!(
            stale_served_paths(conn, ctx, None).expect("rescan deferred overlay"),
            vec![UNPINNED_FILE.to_string()],
        );
        assert!(run_ordinary_overlay_index(conn, ctx));
    });
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn project_read_starts_a_large_unserved_primary_index() {
    use crate::freshness::{
        FOREGROUND_STALE_BUDGET, FreshnessScope, ensure_fresh, stale_served_paths,
    };

    with_incomplete_pin_inventory(false, |conn, ctx| {
        let primary = ctx.rebased(
            ctx.project_root.clone(),
            ctx.project_id.clone(),
            ProjectIndexScope::Single,
        );
        seed_primary_checkout(conn, &primary.project_id, &primary.project_root)
            .expect("register an unserved primary checkout");
        for file in 0..FOREGROUND_STALE_BUDGET {
            write_file(
                &primary.project_root,
                &format!("src/primary_{file}.rs"),
                b"pub fn primary() {}\n",
            );
        }
        let stale = stale_served_paths(conn, &primary, None).expect("scan primary checkout");
        assert!(stale.len() > FOREGROUND_STALE_BUDGET);
        let status = ensure_fresh(&primary, FreshnessScope::ProjectRead).expect("check primary");
        assert!(
            !visibility::visible_tree(conn, &primary)
                .expect("read primary tree")
                .is_empty(),
            "an unserved primary checkout starts its first build: {status:?}"
        );
    });
}

fn overlay_read_watermark(conn: &mut postgres::Client, ctx: &Context) -> Option<String> {
    conn.query_opt(
        "SELECT last_indexed_at::text FROM code_indexed_project_states
         WHERE machine_id = $1 AND project_id = $2",
        &[
            &test_uuid_param(&ctx.machine_id),
            &test_uuid_param(&ctx.project_id),
        ],
    )
    .expect("read overlay watermark")
    .and_then(|row| row.get(0))
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn ordinary_overlay_index_recovers_missing_pins() {
    let marker_only = with_incomplete_pin_inventory(false, run_ordinary_overlay_index);
    let retired_pin = with_incomplete_pin_inventory(true, run_ordinary_overlay_index);
    assert_eq!((marker_only, retired_pin), (true, true));
}

fn run_ordinary_overlay_index(conn: &mut postgres::Client, ctx: &Context) -> bool {
    use crate::search::fts::search_symbols_exact_first_visible;

    crate::commands::index::run(
        ctx,
        &ctx.project_root,
        None,
        None,
        false,
        false,
        false,
        false,
        None,
        crate::output::Format::Json,
    )
    .expect("run ordinary whole-overlay index recovery");
    search_symbols_exact_first_visible(conn, UNPINNED_SYMBOL, ctx, None, None, &[], 10)
        .expect("search after ordinary index")
        .iter()
        .any(|hit| hit.file_path == UNPINNED_FILE && hit.name == UNPINNED_SYMBOL)
}

fn with_incomplete_pin_inventory<T>(
    retire_pin: bool,
    run: impl FnOnce(&mut postgres::Client, &Context) -> T,
) -> T {
    use crate::search::fts::search_symbols_exact_first_visible;

    let (mut conn, database_url) = connect_summary_preservation_test_db();
    let workspace = tempfile::tempdir().expect("create temporary workspace");
    let root = workspace
        .path()
        .canonicalize()
        .expect("canonical workspace");
    let hooks = root.join("hooks");
    let parent_root = root.join("parent");
    let overlay_root = root.join("overlay");
    std::fs::create_dir(&hooks).expect("create hooks directory");
    std::fs::create_dir(&parent_root).expect("create parent directory");
    let parent_id = unique_test_uuid("gcode-unpinned-read-root");
    let overlay_id = unique_test_uuid("gcode-unpinned-read-overlay");
    clean_overlay_projects(&database_url, &overlay_id, &parent_id).expect("pre-clean fixture");
    let _cleanup = OverlayRowsCleanup {
        database_url: database_url.clone(),
        overlay: overlay_id.clone(),
        parent: parent_id.clone(),
    };
    seed_primary_checkout(&mut conn, &parent_id, &parent_root).expect("seed parent checkout");
    let symbol = UNPINNED_SYMBOL;
    let rel = UNPINNED_FILE;
    let hash = index_parent_version(
        &mut conn,
        &parent_id,
        &parent_root,
        rel,
        b"pub fn present_before_pin() {}\n",
        symbol,
    );
    let retained = "src/retained.rs";
    let retained_hash = index_parent_version(
        &mut conn,
        &parent_id,
        &parent_root,
        retained,
        b"pub fn retained_pin() {}\n",
        "retained_pin",
    );
    write_file(&parent_root, ".gitignore", b".gobby/\n");
    git(&parent_root, &hooks, &["init", "-q"]);
    git(&parent_root, &hooks, &["add", "."]);
    git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"]);
    git(
        &parent_root,
        &hooks,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            overlay_root.to_str().expect("UTF-8 overlay path"),
        ],
    );
    let base = git_output(&overlay_root, &hooks, &["rev-parse", "HEAD"]);
    write_isolation_marker(&overlay_root, &parent_root, &parent_id, &base);
    let machine_id = gobby_core::machine::read_local_machine_id().expect("read machine id");
    let mut ctx = machine_context(&database_url, &overlay_id, &overlay_root, &machine_id);
    ctx.index_scope = ProjectIndexScope::Overlay {
        overlay_project_id: overlay_id.clone(),
        overlay_root: overlay_root.clone(),
        parent_project_id: parent_id.clone(),
        parent_root: parent_root.clone(),
    };
    let parent = machine_context(&database_url, &parent_id, &parent_root, &machine_id);
    let parent_hits =
        search_symbols_exact_first_visible(&mut conn, symbol, &parent, None, None, &[], 10)
            .expect("find the symbol in the parent index");
    assert!(parent_hits.iter().any(|hit| hit.name == symbol));
    if retire_pin {
        for (path, content_hash) in [(rel, hash), (retained, retained_hash)] {
            let blob = git_output(
                &parent_root,
                &hooks,
                &["rev-parse", &format!("HEAD:{path}")],
            );
            crate::index::api::file_state::set_selector_git_blob(
                &mut conn,
                &machine_id,
                &parent_id,
                path,
                &content_hash,
                Some(&blob),
            )
            .expect("set committed parent selector");
        }
        let pins = apply_pin(
            &mut conn,
            &machine_id,
            &overlay_id,
            Some(PinSource {
                project_id: &parent_id,
                root: &parent_root,
                base_commit: &base,
            }),
        )
        .expect("pin the overlay");
        assert!(pins.pinned.iter().any(|path| path == rel));
        assert!(pins.pinned.iter().any(|path| path == retained));
        assert!(pins.gaps.iter().all(|path| path != rel));
        assert_eq!(
            conn.execute(
                "DELETE FROM code_overlay_pins
                 WHERE machine_id = $1 AND overlay_project_id = $2 AND file_path = $3",
                &[
                    &test_uuid_param(&machine_id),
                    &test_uuid_param(&overlay_id),
                    &rel
                ],
            )
            .expect("retire the missing pin without adding a gap"),
            1
        );
        let retained_hits = search_symbols_exact_first_visible(
            &mut conn,
            "retained_pin",
            &ctx,
            None,
            None,
            &[],
            10,
        )
        .expect("search the retained pin");
        assert!(retained_hits.iter().any(|hit| hit.file_path == retained));
    } else {
        assert!(
            visibility::visible_tree(&mut conn, &ctx)
                .expect("initial overlay tree")
                .is_empty()
        );
    }
    let initial_hits =
        search_symbols_exact_first_visible(&mut conn, symbol, &ctx, None, None, &[], 10)
            .expect("search the overlay before refresh");
    assert!(initial_hits.is_empty());

    run(&mut conn, &ctx)
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn owned_rows_leave_divergence_without_discovery() {
    let (mut conn, database_url) = connect_summary_preservation_test_db();
    let base = tempfile::tempdir().expect("create temp base");
    let hooks = base.path().join("hooks");
    std::fs::create_dir_all(&hooks).expect("create hooks dir");
    let parent_root = base.path().join("parent");
    std::fs::create_dir_all(&parent_root).expect("create parent root");
    let overlay_root = base.path().join("overlay");
    let dirty = "src/dirty.rs";
    let untracked = "src/untracked.rs";
    let reappear = "src/reappear.rs";

    // Both checkouts hold the pinned content of `dirty` and `reappear`, so the
    // overlay tree is clean against its base.
    write_file(&parent_root, dirty, b"pub fn pinned_dirty() {}\n");
    write_file(&parent_root, reappear, b"pub fn pinned_reappear() {}\n");
    // The overlay's isolation marker is untracked, so the parent ignores it.
    write_file(&parent_root, ".gitignore", b".gobby/\n");
    git(&parent_root, &hooks, &["init", "-q"]);
    git(&parent_root, &hooks, &["add", "."]);
    git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"]);
    git(
        &parent_root,
        &hooks,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            overlay_root.to_str().expect("utf-8 overlay path"),
        ],
    );

    let machine_id = gobby_core::machine::read_local_machine_id().expect("read machine id");
    let parent_project_id = unique_test_uuid("gcode-owned-pin-parent");
    let overlay_project_id = unique_test_uuid("gcode-owned-pin-overlay");
    clean_overlay_projects(&database_url, &overlay_project_id, &parent_project_id)
        .expect("pre-clean overlay rows");
    let _cleanup = OverlayRowsCleanup {
        database_url: database_url.clone(),
        overlay: overlay_project_id.clone(),
        parent: parent_project_id.clone(),
    };
    // Setup only: the overlay's isolation marker names the seed its pins were
    // taken at, so the candidate-only path runs. Assertions below are unchanged.
    let base_sha = git_output(&overlay_root, &hooks, &["rev-parse", "HEAD"]);
    write_isolation_marker(&overlay_root, &parent_root, &parent_project_id, &base_sha);

    // The parent indexes the pinned content, the pins reference it, then the
    // parent moves on to newer content for both paths.
    let pinned_dirty = index_parent_version(
        &mut conn,
        &parent_project_id,
        &parent_root,
        dirty,
        b"pub fn pinned_dirty() {}\n",
        "pinned_dirty",
    );
    let pinned_reappear = index_parent_version(
        &mut conn,
        &parent_project_id,
        &parent_root,
        reappear,
        b"pub fn pinned_reappear() {}\n",
        "pinned_reappear",
    );
    for (rel, hash) in [
        (dirty, pinned_dirty.as_str()),
        (reappear, pinned_reappear.as_str()),
    ] {
        conn.execute(
            "INSERT INTO code_overlay_pins
                (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &db::id_param(&machine_id).expect("machine id"),
                &db::id_param(&overlay_project_id).expect("overlay id"),
                &rel,
                &db::id_param(&parent_project_id).expect("parent id"),
                &hash,
            ],
        )
        .expect("insert pin");
    }
    index_parent_version(
        &mut conn,
        &parent_project_id,
        &parent_root,
        dirty,
        b"pub fn parent_moved_dirty() {}\n",
        "parent_moved_dirty",
    );
    index_parent_version(
        &mut conn,
        &parent_project_id,
        &parent_root,
        reappear,
        b"pub fn parent_moved_reappear() {}\n",
        "parent_moved_reappear",
    );

    // The overlay's own rows: a dirty edit of the pinned file, an untracked
    // file it indexed and then deleted from disk, and a tombstone for the path
    // that reappeared with pinned content.
    let overlay_row = |conn: &mut postgres::Client, rel: &str, source: &[u8], name: &str| {
        let hash = hasher::content_hash(source);
        write_postgres_parsed_file_facts_with_root(
            conn,
            &overlay_project_id,
            &overlay_root,
            rel,
            &hash,
            source,
            vec![test_symbol(&overlay_project_id, rel, &hash, name, 7, &hash)],
        );
    };
    overlay_row(&mut conn, dirty, b"pub fn dirty_edit() {}\n", "dirty_edit");
    overlay_row(
        &mut conn,
        untracked,
        b"pub fn untracked_owned() {}\n",
        "untracked_owned",
    );
    write_tombstone(
        &mut conn,
        None,
        &machine_id,
        &overlay_project_id,
        &overlay_root,
        reappear,
    )
    .expect("tombstone the reappearing path");

    let mut ctx = machine_context(
        &database_url,
        &overlay_project_id,
        &overlay_root,
        &machine_id,
    );
    ctx.index_scope = ProjectIndexScope::Overlay {
        overlay_project_id: overlay_project_id.clone(),
        overlay_root: overlay_root.clone(),
        parent_project_id: parent_project_id.clone(),
        parent_root: parent_root.clone(),
    };
    let visible = |conn: &mut postgres::Client, rel: &str| -> Vec<String> {
        visibility::visible_symbols_for_file(conn, &ctx, rel)
            .expect("read visible symbols")
            .into_iter()
            .map(|symbol| format!("{}:{}", symbol.project_id, symbol.name))
            .collect()
    };
    assert_eq!(
        visible(&mut conn, dirty),
        vec![format!("{overlay_project_id}:dirty_edit")],
        "the overlay's dirty edit shadows the pin before reconciliation"
    );
    assert_eq!(
        visible(&mut conn, untracked),
        vec![format!("{overlay_project_id}:untracked_owned")],
    );
    assert_eq!(visible(&mut conn, reappear), Vec::<String>::new());

    index_files(
        incremental_request(&overlay_root),
        &ctx,
        IndexOptions::default(),
    )
    .expect("overlay reconciliation");

    // Every arm reports together, so one run shows which arms hold and which fail.
    let dirty_after = visible(&mut conn, dirty);
    let untracked_after = visible(&mut conn, untracked);
    let reappear_after = visible(&mut conn, reappear);
    let mut failures = Vec::new();
    if dirty_after != vec![format!("{parent_project_id}:pinned_dirty")] {
        failures.push(format!(
            "a dirty edit reverted to the pinned content inherits the pin and drops its owned row: got {dirty_after:?}"
        ));
    }
    if !untracked_after.is_empty() {
        failures.push(format!(
            "an owned untracked file deleted from disk leaves nothing behind: got {untracked_after:?}"
        ));
    }
    if reappear_after != vec![format!("{parent_project_id}:pinned_reappear")] {
        failures.push(format!(
            "a tombstoned path that reappears with pinned content inherits the pin: got {reappear_after:?}"
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn incremental_request(root: &Path) -> IndexRequest {
    IndexRequest {
        project_root: root.to_path_buf(),
        path_filter: None,
        explicit_files: Vec::new(),
        full: false,
        require_cpp_semantics: false,
        sync_projections: false,
    }
}

#[test]
fn explicit_overlay_file_maps_route_only_requested_files() {
    let root = tempfile::tempdir().expect("create root");
    write_file(root.path(), "src/requested.py", b"VALUE = 1\n");
    write_file(root.path(), "src/unrequested.py", b"VALUE = 2\n");
    write_file(root.path(), "docs/requested.md", b"# Requested\n");

    let mut request = incremental_request(root.path());
    request.explicit_files = vec![
        PathBuf::from("src/requested.py"),
        PathBuf::from("docs/requested.md"),
    ];

    let (ast_by_rel, content_by_rel) = explicit_overlay_file_maps(&request, root.path(), &[], true);

    assert_eq!(
        ast_by_rel.keys().collect::<Vec<_>>(),
        vec![&"src/requested.py".to_string()]
    );
    assert_eq!(
        content_by_rel.keys().collect::<Vec<_>>(),
        vec![&"docs/requested.md".to_string()]
    );
    assert!(!ast_by_rel.contains_key("src/unrequested.py"));
}

#[test]
fn reconcile_uses_child_candidates_only() {
    let base = tempfile::tempdir().expect("create temp base");
    let hooks = base.path().join("hooks");
    std::fs::create_dir_all(&hooks).expect("create hooks dir");
    let parent = base.path().join("parent");
    std::fs::create_dir_all(&parent).expect("create parent root");
    let overlay = base.path().join("overlay");

    for rel in [
        "same.rs",
        "branch_changed.rs",
        "parent_changed.rs",
        "parent_dirty.rs",
    ] {
        write_file(&parent, rel, b"pub fn seed() {}\n");
    }
    // Indexed in the parent but invisible to git in both trees: a generated
    // vault the parent gitignores and the worktree never checks out.
    write_file(&parent, ".gitignore", b"/generated/\n/.gobby/\n");
    write_file(&parent, "generated/page.md", b"# generated\n");
    git(&parent, &hooks, &["init", "-q"]);
    git(&parent, &hooks, &["add", "."]);
    git(&parent, &hooks, &["commit", "-q", "-m", "seed"]);
    git(
        &parent,
        &hooks,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            overlay.to_str().expect("utf-8 overlay path"),
        ],
    );

    // Setup only: the overlay's isolation marker names the seed its pins were
    // taken at, so the candidate-only path runs. Assertions below are unchanged.
    let base_sha = git_output(&overlay, &hooks, &["rev-parse", "HEAD"]);
    write_isolation_marker(&overlay, &parent, "parent-project", &base_sha);

    // The parent moves on after the overlay branched: a commit, a dirty edit,
    // and an untracked file. None of it is the overlay's divergence.
    write_file(&parent, "parent_changed.rs", b"pub fn moved_ahead() {}\n");
    git(
        &parent,
        &hooks,
        &["commit", "-q", "-am", "parent moved ahead"],
    );
    write_file(&parent, "parent_dirty.rs", b"pub fn dirty() {}\n");
    write_file(
        &parent,
        "parent_untracked.rs",
        b"pub fn parent_untracked() {}\n",
    );

    let no_paths: HashMap<String, PathBuf> = HashMap::new();
    let no_states: HashMap<String, IndexedFileState> = HashMap::new();
    let state = || IndexedFileState {
        content_hash: "parent-hash".to_string(),
        language: "text".to_string(),
        git_blob_id: None,
    };
    // Parent rows are never candidates on their own; only the overlay's
    // divergence and the rows it owns are reconciled.
    let parent_files: HashMap<String, IndexedFileState> = [
        "same.rs",
        "branch_changed.rs",
        "parent_changed.rs",
        "parent_dirty.rs",
        "generated/page.md",
    ]
    .into_iter()
    .map(|rel| (rel.to_string(), state()))
    .collect();
    let candidates = || {
        overlay_reconcile_candidates(
            &incremental_request(&overlay),
            &overlay,
            &no_paths,
            &no_paths,
            &parent_files,
            &no_states,
        )
    };

    // No child divergence: the parent's HEAD movement, dirty edit, untracked
    // file, and parent-only ignored row are all ignored.
    assert_eq!(candidates(), Vec::<String>::new());

    // A commit on the overlay branch is divergence from its base.
    write_file(&overlay, "branch_changed.rs", b"pub fn branch() {}\n");
    git(&overlay, &hooks, &["commit", "-q", "-am", "branch change"]);
    assert_eq!(candidates(), vec!["branch_changed.rs"]);

    // An untracked overlay file is divergence too.
    write_file(&overlay, "overlay_untracked.rs", b"pub fn untracked() {}\n");
    assert_eq!(
        candidates(),
        vec!["branch_changed.rs", "overlay_untracked.rs"]
    );
}

#[test]
fn reconcile_falls_back_to_full_discovery() {
    let base = tempfile::tempdir().expect("create temp base");
    let overlay = base.path().join("overlay");
    std::fs::create_dir_all(&overlay).expect("create overlay root");

    let ast_by_rel = HashMap::from([("src/lib.rs".to_string(), overlay.join("src/lib.rs"))]);
    let content_by_rel =
        HashMap::from([("docs/readme.md".to_string(), overlay.join("docs/readme.md"))]);
    let state = || IndexedFileState {
        content_hash: "hash".to_string(),
        language: "rust".to_string(),
        git_blob_id: None,
    };
    let parent_files = HashMap::from([("src/parent_only.rs".to_string(), state())]);
    let overlay_files = HashMap::from([("src/overlay_only.rs".to_string(), state())]);
    let every_source = vec![
        "docs/readme.md",
        "src/lib.rs",
        "src/overlay_only.rs",
        "src/parent_only.rs",
    ];

    // Full mode walks every source, whatever Git would report.
    let mut full = incremental_request(&overlay);
    full.full = true;
    let rels = overlay_reconcile_candidates(
        &full,
        &overlay,
        &ast_by_rel,
        &content_by_rel,
        &parent_files,
        &overlay_files,
    );
    assert_eq!(rels, every_source);

    // No isolation marker: the pin base is unknowable, so divergence is too and
    // every source is reconciled.
    let rels = overlay_reconcile_candidates(
        &incremental_request(&overlay),
        &overlay,
        &ast_by_rel,
        &content_by_rel,
        &parent_files,
        &overlay_files,
    );
    assert_eq!(rels, every_source);

    // A marker names a base, but the overlay is not a repository: the Git
    // read fails, divergence is unknowable, and every source is reconciled.
    write_isolation_marker(
        &overlay,
        base.path(),
        "parent-project",
        "0123456789abcdef0123456789abcdef01234567",
    );
    let rels = overlay_reconcile_candidates(
        &incremental_request(&overlay),
        &overlay,
        &ast_by_rel,
        &content_by_rel,
        &parent_files,
        &overlay_files,
    );
    assert_eq!(rels, every_source);
}

#[test]
fn overlay_reconciliation_actions_cover_inherit_shadow_add_delete() {
    let parent = IndexedFileState {
        content_hash: "parent-hash".to_string(),
        language: "rust".to_string(),
        git_blob_id: None,
    };
    let overlay = IndexedFileState {
        content_hash: "overlay-hash".to_string(),
        language: "rust".to_string(),
        git_blob_id: None,
    };
    let tombstone = IndexedFileState {
        content_hash: visibility::TOMBSTONE_HASH.to_string(),
        language: visibility::TOMBSTONE_LANGUAGE.to_string(),
        git_blob_id: None,
    };

    assert_eq!(
        overlay_reconcile_action(
            true,
            Some("parent-hash"),
            Some(&parent),
            Some(&overlay),
            true
        ),
        OverlayReconcileAction::Inherit
    );
    assert_eq!(
        overlay_reconcile_action(
            true,
            Some("edited-hash"),
            Some(&parent),
            Some(&overlay),
            true
        ),
        OverlayReconcileAction::Index
    );
    assert_eq!(
        overlay_reconcile_action(true, Some("added-hash"), None, None, true),
        OverlayReconcileAction::Index
    );
    assert_eq!(
        overlay_reconcile_action(false, None, Some(&parent), None, true),
        OverlayReconcileAction::Tombstone
    );
    assert_eq!(
        overlay_reconcile_action(false, None, Some(&parent), Some(&tombstone), true),
        OverlayReconcileAction::Skip
    );
    assert_eq!(
        overlay_reconcile_action(false, None, None, Some(&overlay), true),
        OverlayReconcileAction::DeleteOverlay
    );
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn overlay_index_indexes_a_missing_parent_first() {
    let (mut conn, database_url) = connect_summary_preservation_test_db();
    let base = tempfile::tempdir().expect("create temp base");
    let hooks = base.path().join("hooks");
    std::fs::create_dir_all(&hooks).expect("create hooks dir");
    let parent_root = base.path().join("parent");
    std::fs::create_dir_all(&parent_root).expect("create parent root");
    let overlay_root = base.path().join("overlay");
    let rel = "src/lib.rs";
    let unchanged = "src/unchanged.rs";
    write_file(&parent_root, rel, b"pub fn parent_only() {}\n");
    write_file(&parent_root, unchanged, b"pub fn unchanged() {}\n");
    git(&parent_root, &hooks, &["init", "-q"]);
    git(&parent_root, &hooks, &["add", "."]);
    git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"]);
    git(
        &parent_root,
        &hooks,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            overlay_root.to_str().expect("utf-8 overlay path"),
        ],
    );
    write_file(&overlay_root, rel, b"pub fn overlay_only() {}\n");
    git(
        &overlay_root,
        &hooks,
        &["commit", "-q", "-am", "overlay change"],
    );

    let overlay_project_id = unique_test_uuid("gcode-overlay-missing-parent");
    let parent_project_id = unique_test_uuid("gcode-overlay-missing-parent-root");
    cleanup_summary_preservation_project(&mut conn, &overlay_project_id)
        .expect("pre-clean overlay rows");
    cleanup_summary_preservation_project(&mut conn, &parent_project_id)
        .expect("pre-clean parent rows");
    let _overlay_cleanup = SummaryPreservationCleanup {
        database_url: database_url.clone(),
        project_id: overlay_project_id.clone(),
    };
    let _parent_cleanup = SummaryPreservationCleanup {
        database_url: database_url.clone(),
        project_id: parent_project_id.clone(),
    };
    // The parent has a checkout on this machine but no file states yet.
    seed_primary_checkout(&mut conn, &parent_project_id, &parent_root)
        .expect("seed parent checkout");
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1)",
        &[&test_uuid_param(&parent_project_id)],
    )
    .expect("seed parent project state row");

    // The unchanged parent file already has fully projected content, so the
    // parent-first pass must adopt it rather than re-parse it.
    let unchanged_hash = crate::index::hasher::file_content_hash(&parent_root.join(unchanged))
        .expect("hash unchanged parent file");
    let unchanged_file = crate::models::IndexedFile {
        id: crate::models::IndexedFile::make_id(&parent_project_id, unchanged, &unchanged_hash),
        project_id: parent_project_id.clone(),
        file_path: unchanged.to_string(),
        language: "rust".to_string(),
        content_hash: unchanged_hash,
        symbol_count: 41,
        byte_size: 4096,
        indexed_at: String::new(),
    };
    crate::index::api::upsert_file(&mut conn, &unchanged_file)
        .expect("seed fully projected parent content");
    conn.execute(
        "UPDATE code_indexed_files
         SET graph_synced = TRUE, vectors_synced = TRUE
         WHERE id = $1",
        &[&test_uuid_param(&unchanged_file.id)],
    )
    .expect("mark parent projections complete");

    let ctx = Context {
        database_url,
        project_root: overlay_root.clone(),
        project_id: overlay_project_id.clone(),
        quiet: true,
        falkordb: None,
        qdrant: None,
        embedding: None,
        code_vectors: CodeVectorSettings::default(),
        machine_id: gobby_core::machine::read_local_machine_id().expect("read machine id"),
        runtime_config_capture_degraded: false,
        index_lease: None,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: ProjectIndexScope::Overlay {
            overlay_project_id: overlay_project_id.clone(),
            overlay_root: overlay_root.clone(),
            parent_project_id: parent_project_id.clone(),
            parent_root: parent_root.clone(),
        },
    };
    index_files(
        IndexRequest {
            project_root: overlay_root.clone(),
            path_filter: None,
            explicit_files: Vec::new(),
            full: false,
            require_cpp_semantics: false,
            sync_projections: true,
        },
        &ctx,
        IndexOptions::default(),
    )
    .expect("overlay index indexes the missing parent first");

    let parent_uuid = test_uuid_param(&parent_project_id);
    let machine_uuid = test_uuid_param(&ctx.machine_id);
    let parent_states: Vec<String> = conn
        .query(
            "SELECT file_path FROM code_indexed_file_states
             WHERE machine_id = $1 AND project_id = $2
             ORDER BY file_path",
            &[&machine_uuid, &parent_uuid],
        )
        .expect("load parent file states")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        parent_states,
        vec![rel.to_string(), unchanged.to_string()],
        "the parent is indexed on this machine before the overlay pass"
    );
    let adopted_symbols: i32 = conn
        .query_one(
            "SELECT symbol_count FROM code_indexed_files WHERE id = $1",
            &[&test_uuid_param(&unchanged_file.id)],
        )
        .expect("load adopted parent content")
        .get(0);
    assert_eq!(
        adopted_symbols, 41,
        "a fully projected unchanged parent file is adopted, not re-parsed"
    );
    let visible: Vec<String> = visibility::visible_symbols_for_file(&mut conn, &ctx, rel)
        .expect("read visible symbols")
        .into_iter()
        .map(|symbol| format!("{}:{}", symbol.project_id, symbol.name))
        .collect();
    assert_eq!(
        visible,
        vec![format!("{overlay_project_id}:overlay_only")],
        "the overlay serves its own diverged file after the parent-first pass"
    );
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn overlay_index_reports_parent_projection_failure_for_parsed_parent_files() {
    let (mut conn, database_url) = connect_summary_preservation_test_db();
    let base = tempfile::tempdir().expect("create temp base");
    let hooks = base.path().join("hooks");
    std::fs::create_dir_all(&hooks).expect("create hooks dir");
    let parent_root = base.path().join("parent");
    std::fs::create_dir_all(&parent_root).expect("create parent root");
    let overlay_root = base.path().join("overlay");
    let rel = "src/lib.rs";
    write_file(&parent_root, rel, b"pub fn parent_only() {}\n");
    git(&parent_root, &hooks, &["init", "-q"]);
    git(&parent_root, &hooks, &["add", "."]);
    git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"]);
    git(
        &parent_root,
        &hooks,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            overlay_root.to_str().expect("utf-8 overlay path"),
        ],
    );
    write_file(&overlay_root, rel, b"pub fn overlay_only() {}\n");
    git(
        &overlay_root,
        &hooks,
        &["commit", "-q", "-am", "overlay change"],
    );

    let overlay_project_id = unique_test_uuid("gcode-overlay-parent-sync");
    let parent_project_id = unique_test_uuid("gcode-overlay-parent-sync-root");
    cleanup_summary_preservation_project(&mut conn, &overlay_project_id)
        .expect("pre-clean overlay rows");
    cleanup_summary_preservation_project(&mut conn, &parent_project_id)
        .expect("pre-clean parent rows");
    let _overlay_cleanup = SummaryPreservationCleanup {
        database_url: database_url.clone(),
        project_id: overlay_project_id.clone(),
    };
    let _parent_cleanup = SummaryPreservationCleanup {
        database_url: database_url.clone(),
        project_id: parent_project_id.clone(),
    };
    seed_primary_checkout(&mut conn, &parent_project_id, &parent_root)
        .expect("seed parent checkout");
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1)",
        &[&test_uuid_param(&parent_project_id)],
    )
    .expect("seed parent project state row");

    // The parent has no file states, so `src/lib.rs` is parsed during the
    // parent-first pass. Graph and vector projection need the parent context.
    let ctx = Context {
        database_url,
        project_root: overlay_root.clone(),
        project_id: overlay_project_id.clone(),
        quiet: true,
        falkordb: None,
        qdrant: None,
        embedding: None,
        code_vectors: CodeVectorSettings::default(),
        machine_id: gobby_core::machine::read_local_machine_id().expect("read machine id"),
        runtime_config_capture_degraded: false,
        index_lease: None,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: ProjectIndexScope::Overlay {
            overlay_project_id: overlay_project_id.clone(),
            overlay_root: overlay_root.clone(),
            parent_project_id: parent_project_id.clone(),
            parent_root: parent_root.clone(),
        },
    };
    let outcome = index_files(
        IndexRequest {
            project_root: overlay_root.clone(),
            path_filter: None,
            explicit_files: Vec::new(),
            full: false,
            require_cpp_semantics: false,
            sync_projections: true,
        },
        &ctx,
        IndexOptions::default(),
    )
    .expect("overlay index parses the missing parent first");

    assert!(
        outcome.degraded.iter().any(|degradation| matches!(
            degradation,
            crate::index::indexer::IndexDegradation::ParentProjectionSyncFailed {
                parent_project_id: id,
                target: crate::projection::sync::ProjectionTarget::Graph,
                ..
            } if id == &parent_project_id
        )),
        "the parsed parent file is projected under the parent context and its failed graph sync is reported: {:?}",
        outcome.degraded
    );
}

#[test]
#[cfg(gcode_postgres_tests)]
#[serial_test::serial(serial_db, serial_env)]
fn overlay_index_refuses_missing_parent_under_overlay_grant() {
    let refusal = overlay_index_cli_missing_parent_refusal(false);
    assert_eq!(refusal.code, "parent_index_required");
    assert_eq!(refusal.exit_status, 2);
}

#[test]
#[cfg(gcode_postgres_tests)]
#[serial_test::serial(serial_db, serial_env)]
fn overlay_index_cli_explicit_path_refuses_missing_parent_under_overlay_grant() {
    let refusal = overlay_index_cli_missing_parent_refusal(true);
    assert_eq!(refusal.code, "parent_index_required");
    assert_eq!(refusal.exit_status, 2);
}

#[cfg(gcode_postgres_tests)]
fn overlay_index_cli_missing_parent_refusal(explicit_path: bool) -> crate::cli_error::CliError {
    use crate::cli_error::CliError;
    use crate::communities::serial_db::{managed_overlay_principal, seeded_project};
    use crate::config::ServiceConfigSelection;
    use gobby_core::grant::{DirectConnections, managed_direct_grant, write_managed_bootstrap};

    let (mut owner, database_url, parent_id, _parent_cleanup) =
        seeded_project("overlay-missing-parent-grant");
    let tmp = tempfile::tempdir().expect("temporary workspace");
    let root = tmp.path().canonicalize().expect("canonical root");
    let parent_root = root.join("parent");
    let overlay_root = root.join("overlay");
    let rel = "src/lib.rs";
    for workspace in [&parent_root, &overlay_root] {
        std::fs::create_dir_all(workspace.join(".gobby")).expect("create identity directory");
        write_file(workspace, rel, b"pub fn located() {}\n");
        std::fs::write(
            workspace.join(".gobby/project.json"),
            serde_json::json!({"id": parent_id}).to_string(),
        )
        .expect("write project identity");
    }
    std::fs::write(
        overlay_root.join(".gobby/isolation.json"),
        serde_json::json!({
            "parent_project_id": parent_id,
            "parent_project_path": parent_root,
        })
        .to_string(),
    )
    .expect("write overlay marker");
    let overlay_id = crate::project::code_index_id_for_root(&overlay_root);
    let _overlay_cleanup = SummaryPreservationCleanup {
        database_url: database_url.clone(),
        project_id: overlay_id.clone(),
    };
    // The grant is bound to this overlay and the parent has no index yet, so
    // the parent-first pass would need a parent write this credential lacks.
    let managed = managed_overlay_principal(
        &mut owner,
        &database_url,
        &parent_id,
        &parent_root,
        &overlay_root,
        db::id_param(&overlay_id).expect("overlay UUID"),
    );

    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("create isolated home");
    std::fs::write(home.join("machine_id"), managed.machine_id.to_string())
        .expect("write fixture machine identity");
    let mut grant = managed_direct_grant(
        &parent_id,
        &managed.machine_id.to_string(),
        &DirectConnections::postgres(&managed.managed_database_url),
    );
    grant.principal.kind = gobby_core::grant::PrincipalKind::ToolChat;
    grant.principal.execution_id = Some(managed.execution_id.to_string());
    grant.principal.session_id = Some(managed.session_id.to_string());
    let bootstrap =
        write_managed_bootstrap(&home, &grant.with_checksum()).expect("write fixture grant");
    // A bound but non-serving endpoint keeps grant acquisition away from the
    // user's daemon, including inherited daemon URL overrides.
    let daemon = std::net::TcpListener::bind("127.0.0.1:0").expect("isolated endpoint");
    let daemon_url = format!("http://{}", daemon.local_addr().expect("endpoint address"));
    let refusal = temp_env::with_vars(
        [
            ("GOBBY_HOME", Some(home.as_os_str())),
            (
                gobby_core::grant::MANAGED_BOOTSTRAP_ENV,
                Some(bootstrap.as_os_str()),
            ),
            ("GOBBY_DAEMON_URL", Some(std::ffi::OsStr::new(&daemon_url))),
            ("GOBBY_AGENT_RUN_ID", None),
            ("GOBBY_MANAGED_EXECUTION_ID", None),
            ("GOBBY_AGENT_API_TOKEN", None),
            ("GCODE_FRESHNESS_INFLIGHT", None),
        ],
        || {
            let ctx = Context::resolve_with_services(
                Some(overlay_root.to_str().expect("UTF-8 overlay root")),
                true,
                ServiceConfigSelection::database_only().parent_optional(),
            )
            .expect("resolve managed overlay grant");
            assert!(
                ctx.can_refresh_index().expect("overlay write authority"),
                "the grant writes its own overlay"
            );
            let error = crate::commands::index::run(
                &ctx,
                &overlay_root,
                explicit_path.then(|| overlay_root.to_string_lossy().into_owned()),
                None,
                false,
                false,
                false,
                false,
                None,
                crate::output::Format::Json,
            )
            .expect_err("managed overlay grant cannot index its missing parent");
            let typed = error
                .downcast_ref::<CliError>()
                .unwrap_or_else(|| panic!("typed parent refusal, got {error:#}"));
            let parent_root_text = parent_root.to_str().expect("UTF-8 parent root");
            assert!(
                typed.message.contains(parent_root_text),
                "{}",
                typed.message
            );
            assert!(
                typed
                    .recovery
                    .as_deref()
                    .is_some_and(|text| text.contains(parent_root_text)),
                "{:?}",
                typed.recovery
            );
            typed.clone()
        },
    );

    let parent_file_states: i64 = owner
        .query_one(
            "SELECT count(*) FROM code_indexed_file_states WHERE project_id = $1",
            &[&db::id_param(&parent_id).expect("parent UUID")],
        )
        .expect("count parent file states")
        .get(0);
    assert_eq!(
        parent_file_states, 0,
        "a refused overlay index writes no parent rows"
    );
    refusal
}

/// Seeds `rel` as an indexed parent file whose selector records `blob`, and returns its content hash.
fn seed_parent_selector(
    conn: &mut postgres::Client,
    machine_id: &str,
    parent_project_id: &str,
    parent_root: &Path,
    rel: &str,
    blob: Option<&str>,
) -> String {
    let content_hash = hasher::file_content_hash(&parent_root.join(rel)).expect("hash parent file");
    let file = crate::models::IndexedFile {
        id: crate::models::IndexedFile::make_id(parent_project_id, rel, &content_hash),
        project_id: parent_project_id.to_string(),
        file_path: rel.to_string(),
        language: "rust".to_string(),
        content_hash: content_hash.clone(),
        symbol_count: 0,
        byte_size: 0,
        indexed_at: String::new(),
    };
    crate::index::api::upsert_file(conn, &file).expect("seed parent file");
    crate::index::api::file_state::upsert_file_state(
        conn,
        machine_id,
        &file,
        parent_root,
        crate::index::api::IndexWriteMode::Overlay,
    )
    .expect("seed parent file state");
    crate::index::api::file_state::set_selector_git_blob(
        conn,
        machine_id,
        parent_project_id,
        rel,
        &content_hash,
        blob,
    )
    .expect("seed parent selector blob");
    content_hash
}

#[test]
#[cfg_attr(
    not(gcode_postgres_tests),
    ignore = "requires a PostgreSQL test database URL"
)]
#[serial_test::serial(serial_db)]
fn overlay_index_indexes_persisted_pin_gaps() {
    let (mut conn, database_url) = connect_summary_preservation_test_db();
    let base = tempfile::tempdir().expect("create temp base");
    let hooks = base.path().join("hooks");
    std::fs::create_dir_all(&hooks).expect("create hooks dir");
    let parent_root = base.path().join("parent");
    std::fs::create_dir_all(&parent_root).expect("create parent root");
    let overlay_root = base.path().join("overlay");
    let clean = "src/clean.rs";
    let dirty = "src/dirty.rs";
    write_file(&parent_root, clean, b"pub fn clean() {}\n");
    write_file(&parent_root, dirty, b"pub fn dirty() {}\n");
    git(&parent_root, &hooks, &["init", "-q"]);
    git(&parent_root, &hooks, &["add", "."]);
    git(&parent_root, &hooks, &["commit", "-q", "-m", "seed"]);
    git(
        &parent_root,
        &hooks,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt",
            overlay_root.to_str().expect("utf-8 overlay path"),
        ],
    );
    let base_sha = git_output(&overlay_root, &hooks, &["rev-parse", "HEAD"]);
    let clean_blob = git_output(&parent_root, &hooks, &["rev-parse", "HEAD:src/clean.rs"]);

    let overlay_project_id = unique_test_uuid("gcode-overlay-pin-gaps");
    let parent_project_id = unique_test_uuid("gcode-overlay-pin-gaps-root");
    cleanup_summary_preservation_project(&mut conn, &overlay_project_id)
        .expect("pre-clean overlay rows");
    cleanup_summary_preservation_project(&mut conn, &parent_project_id)
        .expect("pre-clean parent rows");
    let _overlay_cleanup = SummaryPreservationCleanup {
        database_url: database_url.clone(),
        project_id: overlay_project_id.clone(),
    };
    let _parent_cleanup = SummaryPreservationCleanup {
        database_url: database_url.clone(),
        project_id: parent_project_id.clone(),
    };
    seed_primary_checkout(&mut conn, &parent_project_id, &parent_root)
        .expect("seed parent checkout");
    let machine_id = gobby_core::machine::read_local_machine_id().expect("read machine id");
    crate::index::api::upsert_project_stats(
        &mut conn,
        &machine_id,
        &crate::models::IndexedProject {
            id: parent_project_id.clone(),
            root_path: parent_root.display().to_string(),
            total_files: 0,
            total_symbols: 0,
            last_indexed_at: String::new(),
            index_duration_ms: 0,
            total_eligible_files: None,
            indexer_version: None,
        },
        crate::index::api::IndexWriteMode::Overlay,
        true,
    )
    .expect("seed parent project state");
    // The parent indexed both files at the base commit. Its working tree then edits `dirty`,
    // and the selector for `dirty` has no blob ID, so the pin leaves `dirty` as a gap.
    seed_parent_selector(
        &mut conn,
        &machine_id,
        &parent_project_id,
        &parent_root,
        clean,
        Some(&clean_blob),
    );
    seed_parent_selector(
        &mut conn,
        &machine_id,
        &parent_project_id,
        &parent_root,
        dirty,
        None,
    );
    write_file(&parent_root, dirty, b"pub fn dirty_edited() {}\n");
    write_isolation_marker(&overlay_root, &parent_root, &parent_project_id, &base_sha);

    let report = apply_pin(
        &mut conn,
        &machine_id,
        &overlay_project_id,
        Some(PinSource {
            project_id: &parent_project_id,
            root: &parent_root,
            base_commit: &base_sha,
        }),
    )
    .expect("pin overlay");
    assert_eq!(report.gaps, vec![dirty.to_string()]);

    let ctx = Context {
        database_url,
        project_root: overlay_root.clone(),
        project_id: overlay_project_id.clone(),
        quiet: true,
        falkordb: None,
        qdrant: None,
        embedding: None,
        code_vectors: CodeVectorSettings::default(),
        machine_id: machine_id.clone(),
        runtime_config_capture_degraded: false,
        index_lease: None,
        indexing: gobby_core::config::IndexingConfig::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: ProjectIndexScope::Overlay {
            overlay_project_id: overlay_project_id.clone(),
            overlay_root: overlay_root.clone(),
            parent_project_id: parent_project_id.clone(),
            parent_root: parent_root.clone(),
        },
    };
    index_files(
        IndexRequest {
            project_root: overlay_root.clone(),
            path_filter: None,
            explicit_files: Vec::new(),
            full: false,
            require_cpp_semantics: false,
            sync_projections: true,
        },
        &ctx,
        IndexOptions::default(),
    )
    .expect("overlay index reads the persisted gaps");

    let overlay_states: Vec<String> = conn
        .query(
            "SELECT file_path FROM code_indexed_file_states
             WHERE machine_id = $1 AND project_id = $2
             ORDER BY file_path",
            &[
                &test_uuid_param(&machine_id),
                &test_uuid_param(&overlay_project_id),
            ],
        )
        .expect("load overlay file states")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(
        overlay_states.contains(&dirty.to_string()),
        "the persisted gap is indexed into the overlay, got {overlay_states:?}"
    );
}
