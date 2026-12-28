//! The scheduled prune keeps the project row, because the project's collection may hold points
//! for as long as the row exists, and deletes only the points that it observed.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use super::*;
use crate::node::hub::job_maintenance::orphaned_projects;
use crate::projection::sync::tests::serial_db::{projected_vectors, respond};
use crate::test_env::code_symbol_collection;
use crate::vector::code_symbols::tests::{accept_with_timeout, read_http_request};

/// A point as an upsert with write stamp `write` leaves it in `project`'s collection.
pub(super) fn point(project: Uuid, id: Uuid, write: &str) -> Value {
    json!({
        "id": id.to_string(),
        "collection": code_symbol_collection(&project.to_string()),
        "payload": {
            "project_id": project.to_string(), "file_path": "src/a.rs", "write_id": write,
        },
    })
}

/// Whether `filter` selects `point`, for the conditions that gcode's deletes use.
fn selects(filter: &Value, point: &Value) -> bool {
    let conditions = filter["must"].as_array().expect("filter conditions");
    conditions.iter().all(|condition| {
        if let Some(ids) = condition["has_id"].as_array() {
            return ids.contains(&point["id"]);
        }
        if let Some(key) = condition.pointer("/is_empty/key").and_then(Value::as_str) {
            return point["payload"][key].is_null();
        }
        let key = condition["key"].as_str().expect("payload condition");
        point["payload"][key] == condition["match"]["value"]
    })
}

/// A vector store that holds real points per collection and applies each delete's filter.
pub(super) struct Store {
    points: Mutex<Vec<Value>>,
}

impl Store {
    pub(super) fn new(points: Vec<Value>) -> Self {
        Self {
            points: Mutex::new(points),
        }
    }

    pub(super) fn upsert(&self, point: Value) {
        let mut points = self.points.lock().expect("points");
        points.retain(|stored| {
            stored["collection"] != point["collection"] || stored["id"] != point["id"]
        });
        points.push(point);
    }

    pub(super) fn delete(&self, collection: &Value, filter: &Value) {
        self.points
            .lock()
            .expect("points")
            .retain(|point| point["collection"] != *collection || !selects(filter, point));
    }

    pub(super) fn points(&self) -> Vec<Value> {
        self.points.lock().expect("points").clone()
    }

    /// Runs one scheduled pass against this store. `on_delete` gets the collection and filter
    /// of each delete, applies it or not, and returns whether the pass receives the reply.
    pub(super) fn prune(
        &self,
        database_url: &str,
        on_delete: impl FnMut(&Value, &Value) -> bool + Send,
    ) -> GlobalPruneOutcome {
        self.prune_watching(database_url, |_| {}, on_delete)
    }

    /// [`Self::prune`], with `on_scan` called with the collection before each read of points.
    pub(super) fn prune_watching(
        &self,
        database_url: &str,
        on_scan: impl FnMut(&Value) + Send,
        on_delete: impl FnMut(&Value, &Value) -> bool + Send,
    ) -> GlobalPruneOutcome {
        self.prune_on_hub(database_url, hub(), on_scan, on_delete)
            .expect("prune")
            .expect("prune ran")
    }

    pub(super) fn prune_on_hub(
        &self,
        database_url: &str,
        mut hub: PruneHub<'_>,
        mut on_scan: impl FnMut(&Value) + Send,
        mut on_delete: impl FnMut(&Value, &Value) -> bool + Send,
    ) -> anyhow::Result<Option<GlobalPruneOutcome>> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("vector service");
        listener.set_nonblocking(true).expect("bounded accepts");
        hub.qdrant = Some(QdrantConfig {
            url: Some(format!(
                "http://{}",
                listener.local_addr().expect("service address")
            )),
            api_key: None,
        });
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(30);
                while !done.load(Ordering::Acquire) && Instant::now() < deadline {
                    let Ok(mut stream) = accept_with_timeout(&listener, Duration::from_millis(100))
                    else {
                        continue;
                    };
                    let request = read_http_request(&mut stream);
                    let path = request.split_whitespace().nth(1).expect("request path");
                    let collection = json!(path.split('/').nth(2).expect("collection"));
                    if request.starts_with("GET ") {
                        respond(
                            &mut stream,
                            json!({"result": {"config": {"params": {"vectors": {"size": 3, "distance": "Cosine"}}}}}),
                        );
                        continue;
                    }
                    let body = request.split_once("\r\n\r\n").expect("request body").1;
                    let body: Value = serde_json::from_str(body).expect("JSON body");
                    if path.contains("/points/delete") {
                        if on_delete(&collection, &body["filter"]) {
                            respond(
                                &mut stream,
                                json!({"result": {"operation_id": 1, "status": "completed"}, "status": "ok"}),
                            );
                        }
                        continue;
                    }
                    on_scan(&collection);
                    let mut points = self.points();
                    points.retain(|point| point["collection"] == collection);
                    respond(
                        &mut stream,
                        json!({"result": {"count": points.len(), "points": points, "next_page_offset": null}}),
                    );
                }
            });
            let outcome = prune_scheduled(
                database_url,
                &hub,
                2,
                &WriteFence::new(DEPLOYMENT, 2),
                || false,
            );
            done.store(true, Ordering::Release);
            outcome
        })
    }
}

pub(super) fn row_exists(conn: &mut Client, project: Uuid) -> bool {
    conn.query_one(
        "SELECT EXISTS (SELECT FROM code_indexed_projects WHERE id = $1)",
        &[&project],
    )
    .expect("read the project row")
    .get(0)
}

/// How many of the project's files a reader on this machine can see.
fn visible_files(conn: &mut Client, database_url: &str, project: Uuid, root: &Path) -> usize {
    let ctx = hub().context(
        database_url,
        &Project {
            id: project,
            root: root.to_path_buf(),
        },
    );
    crate::visibility::visible_tree(conn, &ctx)
        .expect("visible files")
        .len()
}

/// An upsert that was sent before the prune can land after it. The kept row must still lead
/// the orphan sweep to the project, although its selectors and attempts are gone.
#[test]
fn scheduled_prune_keeps_the_row_that_leads_to_a_late_upsert() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    seed_checkout(&mut conn, root.path());
    seed_lease(&mut conn);
    let orphan = seed_orphan(&mut conn, root.path());
    let store = Store::new(vec![point(orphan, Uuid::new_v4(), "early")]);

    let outcome = store.prune(run.url(), |collection, filter| {
        store.delete(collection, filter);
        true
    });
    let left_by_the_prune = store.points();
    store.upsert(point(orphan, Uuid::new_v4(), "late"));

    assert!(left_by_the_prune.is_empty(), "{left_by_the_prune:?}");
    assert!(outcome.completed.contains(&orphan.to_string()));
    assert_eq!(cleanup_state(&mut conn, orphan), (false, false, false));
    assert!(row_exists(&mut conn, orphan), "the prune deleted the row");
    assert!(
        orphaned_projects(&mut conn)
            .expect("orphans")
            .contains(&orphan.to_string()),
        "the orphan sweep must still find the late point's project"
    );
}

/// A repin, a file reset or a pin reset erases every attempt stamp. With no store and no
/// stamp the prune completes, but the row still shows that points may remain. Nothing may
/// read the content that stays with it.
#[test]
fn scheduled_prune_without_a_vector_store_keeps_the_row_when_no_attempt_is_recorded() {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    seed_checkout(&mut conn, root.path());
    seed_lease(&mut conn);
    let orphan = seed_orphan(&mut conn, root.path());
    never_tried(&mut conn, orphan);
    conn.execute(
        "UPDATE code_overlay_pins SET vector_projected = false, vector_attempted_at = NULL
         WHERE overlay_project_id = $1",
        &[&orphan],
    )
    .expect("reset pin");
    let visible_before = visible_files(&mut conn, run.url(), orphan, root.path());

    let outcome = prune_scheduled(
        run.url(),
        &hub(),
        2,
        &WriteFence::new(DEPLOYMENT, 2),
        || false,
    )
    .expect("prune")
    .expect("prune ran");

    assert_ne!(visible_before, 0, "the fixture must start readable");
    assert!(outcome.completed.contains(&orphan.to_string()));
    assert_eq!(cleanup_state(&mut conn, orphan), (false, false, false));
    assert_eq!(
        visible_files(&mut conn, run.url(), orphan, root.path()),
        0,
        "content kept with the row must not be readable"
    );
    assert!(row_exists(&mut conn, orphan), "the prune deleted the row");
    assert!(
        orphaned_projects(&mut conn)
            .expect("orphans")
            .contains(&orphan.to_string())
    );
}

/// The delete reaches the store after a newer sync wrote its points.
#[test]
fn scheduled_prune_delete_that_arrives_after_a_newer_sync_keeps_its_points() {
    check_two_generations(false);
}

/// The delete reaches the store before a newer sync writes its points, and only the reply
/// is lost.
#[test]
fn scheduled_prune_delete_that_arrives_before_a_newer_sync_keeps_its_points() {
    check_two_generations(true);
}

/// The prune's connection stands for a pass that lost its lock: a newer sync completes while
/// the delete is in flight. The newer sync rewrites one of the two observed points.
fn check_two_generations(delete_first: bool) {
    let run = run_database();
    let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
    let root = tempfile::tempdir().expect("fixture checkout");
    seed_checkout(&mut conn, root.path());
    seed_lease(&mut conn);
    let orphan = seed_orphan(&mut conn, root.path());
    let (rewritten, stale) = (Uuid::new_v4(), Uuid::new_v4());
    let store = Store::new(vec![
        point(orphan, rewritten, "old"),
        point(orphan, stale, "old"),
    ]);
    let newer = point(orphan, rewritten, "new");
    let mut deletes = 0;

    let outcome = store.prune(run.url(), |collection, filter| {
        deletes += 1;
        if delete_first {
            store.delete(collection, filter);
        }
        store.upsert(newer.clone());
        let mut writer = connect_readwrite_without_grant(run.url()).expect("newer sync");
        writer
            .execute(
                "UPDATE code_indexed_files
                 SET vectors_synced = true, vector_sync_attempted_at = now()
                 WHERE project_id = $1",
                &[&orphan],
            )
            .expect("newer file sync");
        writer
            .execute(
                "UPDATE code_overlay_pins
                 SET vector_projected = true, vector_attempted_at = now()
                 WHERE overlay_project_id = $1",
                &[&orphan],
            )
            .expect("newer pin sync");
        if !delete_first {
            store.delete(collection, filter);
        }
        false
    });

    assert_eq!(deletes, 1, "both points carry one write stamp");
    assert!(!outcome.completed.contains(&orphan.to_string()));
    assert_eq!(store.points(), [newer], "only the older point may go");
    assert_eq!(
        projected_vectors(&mut conn, orphan),
        (true, true, false),
        "(file synced, pin projected, pin attempt cleared) of the newer sync"
    );
}
