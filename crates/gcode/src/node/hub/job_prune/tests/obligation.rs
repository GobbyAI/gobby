//! An unconfirmed vector delete leaves an obligation: a `code_index_prune_dirty_projects` row
//! whose reason names the attempt. It leads later passes back to the project, with or without
//! a selector, until one attempt is confirmed in full.

use super::retained_row::{Store, point, row_exists};
use super::*;
use crate::projection::sync::tests::serial_db::projected_vectors;

const OBLIGATION: &str = "vector_delete_unconfirmed:";

/// Every dirty row of `project` as `(machine, reason)`.
fn dirty_rows(conn: &mut Client, project: Uuid) -> Vec<(Uuid, String)> {
    conn.query(
        "SELECT machine_id, reason FROM code_index_prune_dirty_projects
         WHERE project_id = $1 ORDER BY reason",
        &[&project],
    )
    .expect("read dirty rows")
    .iter()
    .map(|row| (row.get(0), row.get(1)))
    .collect()
}

fn write_dirty(conn: &mut Client, machine: Uuid, project: Uuid, root: &Path, reason: &str) {
    conn.execute(
        "INSERT INTO code_index_prune_dirty_projects (machine_id, project_id, root_path, reason)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (machine_id, project_id) DO UPDATE SET reason = excluded.reason",
        &[
            &machine,
            &project,
            &root.to_str().expect("fixture root"),
            &reason,
        ],
    )
    .expect("write a dirty row");
}

fn new_obligation() -> String {
    format!("{OBLIGATION}{}", Uuid::new_v4())
}

fn select(conn: &mut Client, machine: Uuid, project: Uuid) {
    conn.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path)
         VALUES ($1, $2, '/elsewhere')",
        &[&machine, &project],
    )
    .expect("select the project");
}

fn selected(conn: &mut Client, project: Uuid) -> bool {
    cleanup_state(conn, project).0
}

struct Fixture {
    run: RunDatabase,
    conn: Client,
    root: tempfile::TempDir,
    orphan: Uuid,
}

fn seed_foreign_machine(conn: &mut Client) -> Uuid {
    let foreign = Uuid::new_v4();
    conn.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         SELECT $1, 'prune-foreign', owner_user_id FROM machines WHERE id = $2::text::uuid",
        &[&foreign, &MACHINE],
    )
    .expect("foreign machine");
    foreign
}

impl Fixture {
    fn new() -> Self {
        let run = run_database();
        let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
        let root = tempfile::tempdir().expect("fixture checkout");
        seed_checkout(&mut conn, root.path());
        seed_lease(&mut conn);
        let orphan = seed_orphan(&mut conn, root.path());
        Self {
            run,
            conn,
            root,
            orphan,
        }
    }

    /// One pass whose deletes never reach the store and get no reply. Returns the obligation.
    fn lose_the_delete(&mut self, store: &Store) -> String {
        let mut deletes = 0;
        let outcome = store.prune(self.run.url(), |_, _| {
            deletes += 1;
            false
        });
        assert_eq!(deletes, 1, "the pass must stop at the first lost reply");
        assert!(!outcome.completed.contains(&self.orphan.to_string()));
        let rows = dirty_rows(&mut self.conn, self.orphan);
        let [(machine, reason)] = rows.as_slice() else {
            panic!("one row must record the unconfirmed delete: {rows:?}");
        };
        assert_eq!(*machine, db::id_param(MACHINE).expect("hub machine"));
        assert!(reason.starts_with(OBLIGATION), "{reason}");
        reason.clone()
    }

    /// One pass that must not send a delete, with everything about the obligation unchanged.
    fn pass_must_defer(&mut self, store: &Store, obligation: &str) {
        let before = store.points();
        let mut deletes = 0;
        store.prune(self.run.url(), |collection, filter| {
            deletes += 1;
            store.delete(collection, filter);
            true
        });
        assert_eq!(deletes, 0, "a protected project must get no delete");
        assert_eq!(store.points(), before);
        assert_eq!(
            dirty_rows(&mut self.conn, self.orphan),
            [(
                db::id_param(MACHINE).expect("hub machine"),
                obligation.to_owned()
            )],
            "the protected project must keep its obligation"
        );
    }

    /// One pass with working deletes that must clear the points and settle.
    fn pass_must_settle(&mut self, store: &Store) {
        let outcome = store.prune(self.run.url(), |collection, filter| {
            store.delete(collection, filter);
            true
        });
        assert!(store.points().is_empty(), "{:?}", store.points());
        assert_eq!(dirty_rows(&mut self.conn, self.orphan), []);
        assert!(!selected(&mut self.conn, self.orphan));
        assert!(row_exists(&mut self.conn, self.orphan));
        assert!(outcome.completed.contains(&self.orphan.to_string()));
    }
}

/// `mark_failed` runs after the lost reply, and must not replace the reason. A later machine
/// that selects the project stops the retry. When it leaves, only the obligation still leads
/// to the project, because this machine's selector is gone.
#[test]
fn an_unconfirmed_delete_waits_for_a_foreign_selector_and_then_settles_without_its_own() {
    let mut fixture = Fixture::new();
    let store = Store::new(vec![point(fixture.orphan, Uuid::new_v4(), "old")]);
    let obligation = fixture.lose_the_delete(&store);
    let foreign = seed_foreign_machine(&mut fixture.conn);
    select(&mut fixture.conn, foreign, fixture.orphan);

    fixture.pass_must_defer(&store, &obligation);

    fixture
        .conn
        .execute(
            "DELETE FROM code_indexed_project_states WHERE project_id = $1",
            &[&fixture.orphan],
        )
        .expect("drop every selector");
    fixture.pass_must_settle(&store);
}

/// A pin that names the project as its source stops the retry until it goes.
#[test]
fn an_unconfirmed_delete_waits_for_a_source_pin_and_then_settles() {
    let mut fixture = Fixture::new();
    let store = Store::new(vec![point(fixture.orphan, Uuid::new_v4(), "old")]);
    let obligation = fixture.lose_the_delete(&store);
    let overlay = Uuid::new_v4();
    fixture
        .conn
        .execute(
            "INSERT INTO code_indexed_projects (id) VALUES ($1)",
            &[&overlay],
        )
        .expect("overlay project");
    fixture
        .conn
        .execute(
            "INSERT INTO code_overlay_pins
                (machine_id, overlay_project_id, file_path, source_project_id, content_hash)
             VALUES ($1::text::uuid, $2, 'src/a.rs', $3, 'h')",
            &[&MACHINE, &overlay, &fixture.orphan],
        )
        .expect("pin of the project's file");

    fixture.pass_must_defer(&store, &obligation);

    fixture
        .conn
        .execute(
            "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1",
            &[&overlay],
        )
        .expect("drop the pin");
    fixture.pass_must_settle(&store);
}

/// A failure that sent no delete left no points behind, so it must not keep a project without
/// a store due. Only the reason of an unconfirmed delete does.
#[test]
fn only_an_unconfirmed_delete_keeps_a_storeless_project_due() {
    for (reason, due) in [
        ("operator_prune_failed".to_owned(), false),
        (new_obligation(), true),
    ] {
        let mut fixture = Fixture::new();
        let machine = db::id_param(MACHINE).expect("hub machine");
        never_tried(&mut fixture.conn, fixture.orphan);
        fixture
            .conn
            .execute(
                "UPDATE code_overlay_pins SET vector_projected = false, vector_attempted_at = NULL
                 WHERE overlay_project_id = $1",
                &[&fixture.orphan],
            )
            .expect("reset pin");
        write_dirty(
            &mut fixture.conn,
            machine,
            fixture.orphan,
            fixture.root.path(),
            &reason,
        );

        let outcome = prune_scheduled(
            fixture.run.url(),
            &hub(),
            2,
            &WriteFence::new(DEPLOYMENT, 2),
            || false,
        )
        .expect("prune")
        .expect("prune ran");

        let expected = if due {
            vec![(machine, reason.clone())]
        } else {
            Vec::new()
        };
        assert_eq!(dirty_rows(&mut fixture.conn, fixture.orphan), expected);
        assert_eq!(selected(&mut fixture.conn, fixture.orphan), due, "{reason}");
        assert_eq!(
            outcome.completed.contains(&fixture.orphan.to_string()),
            !due,
            "{reason}"
        );
    }
}

/// A checkout that came back prunes normally. Its success says nothing about the older delete,
/// so it clears an ordinary reason and keeps an obligation.
#[test]
fn a_returned_checkout_keeps_its_unconfirmed_delete() {
    for (reason, kept) in [
        ("operator_prune_failed".to_owned(), false),
        (new_obligation(), true),
    ] {
        let run = run_database();
        let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
        let root = tempfile::tempdir().expect("fixture checkout");
        let live = seed_checkout(&mut conn, root.path());
        let project = db::id_param(&live).expect("live project");
        seed_lease(&mut conn);
        let machine = db::id_param(MACHINE).expect("hub machine");
        write_dirty(&mut conn, machine, project, root.path(), &reason);

        let outcome = prune_scheduled(
            run.url(),
            &hub(),
            2,
            &WriteFence::new(DEPLOYMENT, 2),
            || false,
        )
        .expect("prune")
        .expect("prune ran");

        assert_eq!(outcome.completed, [live]);
        assert!(selected(&mut conn, project));
        let expected = if kept {
            vec![(machine, reason)]
        } else {
            Vec::new()
        };
        assert_eq!(dirty_rows(&mut conn, project), expected);
    }
}

/// Another machine's obligation is the only trace of a deleted project. No graph store is
/// configured, so the attempt must fail there. That it was tried shows that it was found.
#[test]
fn a_deleted_project_is_found_through_another_machines_unconfirmed_delete() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    let deleted = seed_checkout(&mut conn, root.path());
    let project = db::id_param(&deleted).expect("deleted project");
    seed_lease(&mut conn);
    let foreign = seed_foreign_machine(&mut conn);
    let obligation = new_obligation();
    write_dirty(&mut conn, foreign, project, root.path(), &obligation);
    conn.execute(
        "UPDATE projects SET deleted_at = now() WHERE id = $1",
        &[&project],
    )
    .expect("soft-delete the project");
    conn.execute(
        "DELETE FROM code_indexed_project_states WHERE project_id = $1",
        &[&project],
    )
    .expect("drop every selector");

    let outcome = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 2),
        || false,
    )
    .expect("prune")
    .expect("prune ran");

    assert_eq!(outcome.failed.len(), 1, "{outcome:?}");
    assert_eq!(outcome.failed[0]["project_id"], json!(deleted));
    assert!(dirty_rows(&mut conn, project).contains(&(foreign, obligation)));
}

#[test]
fn a_deleted_project_settles_only_obligations_it_observed_while_deleted() {
    let graph = gobby_test_support::falkor_store::isolated_falkor()
        .expect("isolated graph store")
        .expect("deleted project cleanup requires the isolated graph store");
    for (write_later, reinstate) in [(false, false), (true, false), (false, true)] {
        let run = run_database();
        let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
        let root = tempfile::tempdir().expect("fixture checkout");
        let project = db::id_param(&seed_checkout(&mut conn, root.path())).expect("project ID");
        seed_lease(&mut conn);
        let foreign = seed_foreign_machine(&mut conn);
        let old = new_obligation();
        let newer = new_obligation();
        write_dirty(&mut conn, foreign, project, root.path(), &old);
        conn.execute(
            "UPDATE projects SET deleted_at = now() WHERE id = $1",
            &[&project],
        )
        .expect("delete project");
        conn.execute(
            "DELETE FROM code_indexed_project_states WHERE project_id = $1",
            &[&project],
        )
        .expect("drop every selector");
        let mut hub = hub();
        hub.falkor = Some(FalkorConfig {
            host: graph.host.clone(),
            port: graph.port,
            password: Some(graph.password.clone()),
        });
        let old_point = point(project, Uuid::new_v4(), "old");
        let store = Store::new(vec![old_point.clone()]);
        let outcome = store
            .prune_on_hub(
                run.url(),
                hub,
                |_| {
                    if reinstate {
                        let mut other =
                            connect_readwrite_without_grant(run.url()).expect("registry");
                        other
                            .execute(
                                "UPDATE projects SET deleted_at = NULL WHERE id = $1",
                                &[&project],
                            )
                            .expect("reinstate project during scan");
                        select(&mut other, foreign, project);
                    }
                },
                |collection, filter| {
                    if write_later {
                        let mut other =
                            connect_readwrite_without_grant(run.url()).expect("other machine");
                        write_dirty(&mut other, foreign, project, root.path(), &newer);
                    }
                    store.delete(collection, filter);
                    true
                },
            )
            .expect("prune")
            .expect("prune ran");

        assert!(outcome.failed.is_empty(), "{outcome:?}");
        if reinstate {
            assert_eq!(store.points(), [old_point]);
            assert_eq!(dirty_rows(&mut conn, project), [(foreign, old)]);
            assert!(selected(&mut conn, project));
        } else {
            assert!(store.points().is_empty());
            assert!(outcome.completed.contains(&project.to_string()));
            let expected = if write_later {
                vec![(foreign, newer)]
            } else {
                vec![]
            };
            assert_eq!(dirty_rows(&mut conn, project), expected);
        }
    }
}

/// A confirmed scan covers every delete that was unconfirmed before it, whichever machine sent
/// it. A row that another machine writes during the attempt is newer and must stay.
#[test]
fn a_confirmed_attempt_retires_only_the_unconfirmed_deletes_it_read_before_its_scan() {
    for written_during_the_delete in [false, true] {
        let mut fixture = Fixture::new();
        let foreign = seed_foreign_machine(&mut fixture.conn);
        write_dirty(
            &mut fixture.conn,
            foreign,
            fixture.orphan,
            fixture.root.path(),
            &new_obligation(),
        );
        let newer = new_obligation();
        let store = Store::new(vec![point(fixture.orphan, Uuid::new_v4(), "old")]);
        let mut deletes = 0;

        store.prune(fixture.run.url(), |collection, filter| {
            deletes += 1;
            if written_during_the_delete {
                let mut other =
                    connect_readwrite_without_grant(fixture.run.url()).expect("other machine");
                write_dirty(
                    &mut other,
                    foreign,
                    fixture.orphan,
                    fixture.root.path(),
                    &newer,
                );
            }
            store.delete(collection, filter);
            true
        });

        assert_eq!(deletes, 1);
        assert!(store.points().is_empty());
        let expected = if written_during_the_delete {
            vec![(foreign, newer)]
        } else {
            Vec::new()
        };
        assert_eq!(dirty_rows(&mut fixture.conn, fixture.orphan), expected);
    }
}

#[test]
fn selector_retirement_rechecks_the_registry_inside_the_final_write() {
    for protected in [false, true] {
        let mut fixture = Fixture::new();
        let project = fixture.orphan;
        let machine = db::id_param(MACHINE).expect("hub machine");
        never_tried(&mut fixture.conn, project);
        fixture
            .conn
            .execute(
                "DELETE FROM code_overlay_pins WHERE overlay_project_id = $1",
                &[&project],
            )
            .expect("no pending pin projection");
        if protected {
            let foreign = seed_foreign_machine(&mut fixture.conn);
            select(&mut fixture.conn, foreign, project);
        }
        let project = Project {
            id: project,
            root: fixture.root.path().join("missing"),
        };
        let ctx = hub().context(fixture.run.url(), &project);
        let target = Target {
            machine,
            project: project.id,
            root: &project.root,
            registry: Registry::Unregistered,
        };
        let fence = WriteFence::new(DEPLOYMENT, 2);
        let mut guard = PruneGuard::Scheduled {
            fence: &fence,
            should_stop: &mut || {
                let mut registry =
                    connect_readwrite_without_grant(fixture.run.url()).expect("registry client");
                registry
                    .execute(
                        "INSERT INTO projects (id, name) VALUES ($1, 'new registry project')",
                        &[&project.id],
                    )
                    .expect("register before selector retirement");
                false
            },
        };

        let outcome = reconcile::project(&mut fixture.conn, &target, &ctx, &mut guard)
            .expect("registry recheck defers cleanup");

        assert!(matches!(outcome, ProjectResult::Skipped(_)));
        let local_selector: bool = fixture.conn.query_one(
            "SELECT EXISTS (SELECT FROM code_indexed_project_states WHERE project_id = $1 AND machine_id = $2)",
            &[&project.id, &machine],
        ).expect("local selector").get(0);
        assert!(local_selector);
    }
}

/// This pass stands for one that lost its lock: a newer attempt of the same machine opens
/// while the older delete is in flight. The older success must settle nothing.
#[test]
fn an_older_success_keeps_a_newer_unconfirmed_delete() {
    let mut fixture = Fixture::new();
    let machine = db::id_param(MACHINE).expect("hub machine");
    let newer = new_obligation();
    let store = Store::new(vec![point(fixture.orphan, Uuid::new_v4(), "old")]);

    let outcome = store.prune(fixture.run.url(), |collection, filter| {
        let mut other = connect_readwrite_without_grant(fixture.run.url()).expect("newer attempt");
        write_dirty(
            &mut other,
            machine,
            fixture.orphan,
            fixture.root.path(),
            &newer,
        );
        store.delete(collection, filter);
        true
    });

    assert_eq!(
        dirty_rows(&mut fixture.conn, fixture.orphan),
        [(machine, newer)]
    );
    assert!(selected(&mut fixture.conn, fixture.orphan));
    assert!(!outcome.completed.contains(&fixture.orphan.to_string()));
}

/// Two write stamps make two batches. The first is confirmed and the second reply is lost.
#[test]
fn a_partly_confirmed_delete_stays_due_and_the_retry_finishes_it() {
    let mut fixture = Fixture::new();
    let store = Store::new(vec![
        point(fixture.orphan, Uuid::new_v4(), "first"),
        point(fixture.orphan, Uuid::new_v4(), "second"),
    ]);
    let mut deletes = 0;

    let outcome = store.prune(fixture.run.url(), |collection, filter| {
        deletes += 1;
        if deletes == 1 {
            store.delete(collection, filter);
        }
        deletes == 1
    });

    assert_eq!(deletes, 2, "one delete per write stamp");
    assert_eq!(store.points().len(), 1);
    assert!(!outcome.completed.contains(&fixture.orphan.to_string()));
    let rows = dirty_rows(&mut fixture.conn, fixture.orphan);
    assert!(
        matches!(rows.as_slice(), [(_, reason)] if reason.starts_with(OBLIGATION)),
        "{rows:?}"
    );
    assert!(selected(&mut fixture.conn, fixture.orphan));
    fixture.pass_must_settle(&store);
}

#[test]
fn scheduled_prune_rechecks_the_lease_between_delete_batches() {
    let fixture = Fixture::new();
    let store = Store::new(vec![
        point(fixture.orphan, Uuid::new_v4(), "first"),
        point(fixture.orphan, Uuid::new_v4(), "second"),
    ]);
    let mut deletes = 0;
    let result = store.prune_on_hub(
        fixture.run.url(),
        hub(),
        |_| {},
        |collection, filter| {
            deletes += 1;
            store.delete(collection, filter);
            let mut owner =
                connect_readwrite_without_grant(fixture.run.url()).expect("lease owner");
            owner
                .execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 3 WHERE deployment_token = $1",
                    &[&DEPLOYMENT],
                )
                .expect("rotate lease after first batch");
            true
        },
    );

    assert_eq!(deletes, 1);
    assert_eq!(store.points().len(), 1);
    let Err(error) = result else {
        panic!("stale lease must refuse the second batch")
    };
    assert!(matches!(
        error.downcast_ref::<sync::GuardedError>(),
        Some(sync::GuardedError::Stale(_))
    ));
    let mut conn = fixture.conn;
    assert!(selected(&mut conn, fixture.orphan));
    assert_eq!(dirty_rows(&mut conn, fixture.orphan).len(), 1);
}

/// A sync of the project's file completes after the attempt starts and before its points are
/// read, so the scan returns the newer point. The file must keep both its flag and its point.
/// The pinned file did not change, so its point still goes.
#[test]
fn a_sync_completed_during_the_scan_keeps_its_flag_and_its_points() {
    let mut fixture = Fixture::new();
    let orphan = fixture.orphan;
    let mut pinned = point(orphan, Uuid::new_v4(), "old");
    pinned["payload"]["file_path"] = json!("src/pinned.rs");
    let rewritten = Uuid::new_v4();
    let newer = point(orphan, rewritten, "new");
    let store = Store::new(vec![point(orphan, rewritten, "old"), pinned]);
    let mut scans = 0;

    let outcome = store.prune_watching(
        fixture.run.url(),
        |_| {
            scans += 1;
            if scans == 1 {
                store.upsert(newer.clone());
                connect_readwrite_without_grant(fixture.run.url())
                    .expect("newer sync")
                    .execute(
                        "UPDATE code_indexed_files
                         SET vectors_synced = true, vector_sync_attempted_at = now()
                         WHERE project_id = $1",
                        &[&orphan],
                    )
                    .expect("newer file sync");
            }
        },
        |collection, filter| {
            store.delete(collection, filter);
            true
        },
    );

    assert_eq!(store.points(), [newer], "only the pinned point may go");
    assert_eq!(
        projected_vectors(&mut fixture.conn, orphan),
        (true, false, true),
        "(file synced, pin projected, pin attempt cleared)"
    );
    assert!(selected(&mut fixture.conn, orphan));
    assert!(!outcome.completed.contains(&orphan.to_string()));
}

/// An older gcode wrote a point without a stamp. A delete cannot tell it from a rewrite, so it
/// stays and keeps the project due, while the stamped point goes.
#[test]
fn a_point_without_a_write_stamp_is_kept_and_keeps_the_project_due() {
    let mut fixture = Fixture::new();
    let mut unstamped = point(fixture.orphan, Uuid::new_v4(), "none");
    unstamped["payload"]
        .as_object_mut()
        .expect("payload")
        .remove("write_id");
    let store = Store::new(vec![
        unstamped.clone(),
        point(fixture.orphan, Uuid::new_v4(), "old"),
    ]);

    let outcome = store.prune(fixture.run.url(), |collection, filter| {
        store.delete(collection, filter);
        true
    });

    assert_eq!(store.points(), [unstamped]);
    let rows = dirty_rows(&mut fixture.conn, fixture.orphan);
    assert!(
        matches!(rows.as_slice(), [(_, reason)] if reason.starts_with(OBLIGATION)),
        "{rows:?}"
    );
    assert!(selected(&mut fixture.conn, fixture.orphan));
    assert!(!outcome.completed.contains(&fixture.orphan.to_string()));
}

#[test]
fn scheduled_prune_keeps_points_without_the_target_project_label() {
    for confirm_delete in [true, false] {
        let mut fixture = Fixture::new();
        let local = point(fixture.orphan, Uuid::new_v4(), "write");
        let mut foreign = point(fixture.orphan, Uuid::new_v4(), "write");
        foreign["payload"]["project_id"] = json!(Uuid::new_v4().to_string());
        let mut unowned = point(fixture.orphan, Uuid::new_v4(), "write");
        unowned["payload"]
            .as_object_mut()
            .expect("payload")
            .remove("project_id");
        let store = Store::new(vec![local.clone(), foreign.clone(), unowned.clone()]);
        let mut deletes = 0;

        let outcome = store.prune(fixture.run.url(), |collection, filter| {
            deletes += 1;
            assert_eq!(
                filter["must"][1]["match"]["value"],
                local["payload"]["project_id"]
            );
            if confirm_delete {
                store.delete(collection, filter);
            }
            confirm_delete
        });

        assert_eq!(deletes, 1, "only the target-owned point may be deleted");
        let mut expected = vec![foreign, unowned];
        if !confirm_delete {
            expected.insert(0, local);
        }
        assert_eq!(store.points(), expected);
        let rows = dirty_rows(&mut fixture.conn, fixture.orphan);
        assert!(matches!(rows.as_slice(), [(_, reason)] if reason.starts_with(OBLIGATION)));
        assert!(selected(&mut fixture.conn, fixture.orphan));
        assert!(!outcome.completed.contains(&fixture.orphan.to_string()));
    }
}

#[test]
fn operator_prune_clears_legacy_vectors_for_deleted_or_missing_checkouts() {
    let graph = gobby_test_support::falkor_store::isolated_falkor()
        .expect("isolated graph store")
        .expect("operator cleanup requires the isolated graph store");
    for deleted in [false, true] {
        let run = run_database();
        let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
        let root = tempfile::tempdir().expect("fixture checkout");
        let project = db::id_param(&seed_checkout(&mut conn, root.path())).expect("project ID");
        if deleted {
            conn.execute(
                "UPDATE projects SET deleted_at = now() WHERE id = $1",
                &[&project],
            )
            .expect("delete project");
        } else {
            let missing = root.path().join("missing");
            conn.execute(
                "UPDATE code_indexed_project_states SET root_path = $1 WHERE project_id = $2",
                &[&missing.to_string_lossy(), &project],
            )
            .expect("point selector at missing checkout");
        }
        let (url, requests) = crate::vector::code_symbols::tests::spawn_http_responses(vec![
            (200, json!({"result": {"count": 1}})),
            (200, json!({"result": {"status": "completed"}})),
        ]);
        let mut hub = hub();
        hub.falkor = Some(FalkorConfig {
            host: graph.host.clone(),
            port: graph.port,
            password: Some(graph.password.clone()),
        });
        hub.qdrant = Some(QdrantConfig {
            url: Some(url),
            api_key: None,
        });

        let outcome = prune_all(run.url(), &hub, 2, PruneEntry::Wait, true)
            .expect("operator prune")
            .expect("prune ran");

        let requests = requests.join().expect("vector requests");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("/points/count "));
        assert!(requests[1].contains("/points/delete?wait=true "));
        for request in requests {
            let (_, body) = request.split_once("\r\n\r\n").expect("HTTP body");
            let body: serde_json::Value = serde_json::from_str(body).expect("request JSON");
            assert_eq!(
                body["filter"]["must"],
                json!([
                    {"key": "project_id", "match": {"value": project.to_string()}}
                ])
            );
        }
        assert_eq!(outcome.completed, [project.to_string()]);
        assert_eq!(cleanup_state(&mut conn, project), (false, false, false));
        assert!(dirty_rows(&mut conn, project).is_empty());
    }
}
