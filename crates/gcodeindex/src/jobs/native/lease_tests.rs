//! Exercise the stores returned by the native binding, with a real lease and a
//! separate observer. A successful empty update is not evidence of refusal.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::jobs::maintenance::MaintenanceStore;
use crate::jobs::maintenance_sweep::SweepStore;
use crate::jobs::sync::{IndexedFile, SyncStore};
use gobby_code::node::hub::job_trigger::index_files;
use gobby_code::test_env::{
    reset_graph_sync_for_project, reset_pin_graph_projection, reset_vectors_sync_for_project,
};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const PROJECT: &str = "5c4b3a29-1807-4f6e-8d5c-4b3a29180716";
const ORPHAN: &str = "5c4b3a29-1807-4f6e-8d5c-4b3a29180717";
const GRAPH: &str = "5c4b3a29-1807-4f6e-8d5c-4b3a29180718";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Authority {
    Live,
    Superseded,
    Revoked,
    Rebound,
}

#[test]
fn superseded_hub_refuses_every_store_mutation() {
    // test-quality: allow NO_ASSERTION -- exercise_stores asserts the result and persisted state of every mutation for this authority.
    exercise_stores(Authority::Superseded);
}

#[test]
fn revoked_hub_refuses_every_store_mutation() {
    // test-quality: allow NO_ASSERTION -- exercise_stores asserts the result and persisted state of every mutation for this authority.
    exercise_stores(Authority::Revoked);
}

#[test]
fn old_stores_refuse_every_mutation_after_pool_rebind() {
    // test-quality: allow NO_ASSERTION -- exercise_stores asserts the result and persisted state of every mutation for this authority.
    exercise_stores(Authority::Rebound);
}

#[test]
fn live_hub_commits_every_store_mutation() {
    // test-quality: allow NO_ASSERTION -- exercise_stores asserts the result and persisted state of every mutation for this authority.
    exercise_stores(Authority::Live);
}

fn exercise_stores(authority: Authority) {
    let base = database_url_for_tests().expect("isolated test hub");
    let guard = check_test_hub(Some(&base), &|name| std::env::var(name).ok(), None)
        .expect("guarded test hub");
    let run = start_run_database(&guard).expect("run database");
    let mut observer = connect_readwrite_without_grant(run.url()).expect("observer");
    gobby_core::schema::SchemaRunner::new(&mut observer, "public")
        .expect("schema runner")
        .with_catalog_lock_wait(
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()
        .expect("apply schema");
    let home = tempfile::tempdir().expect("home");
    let root = home.path().canonicalize().expect("canonical root");
    std::fs::write(root.join("machine_id"), MACHINE).expect("machine id");
    std::fs::create_dir(root.join(".gobby")).expect("project marker directory");
    std::fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )
    .expect("project marker");
    std::fs::write(root.join("lib.rs"), "pub fn sample() -> i32 { 42 }\n").expect("source file");
    observer
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{MACHINE}', 'store@example.invalid', 'fixture', 'fixture');
         INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{MACHINE}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture');
         INSERT INTO code_indexed_projects (id) VALUES ('{ORPHAN}');"
        ))
        .expect("seed registry");
    observer
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&MACHINE, &PROJECT, &root.to_str().expect("root")],
        )
        .expect("checkout");
    index_files(
        run.url(),
        MACHINE,
        &root,
        &[PathBuf::from("lib.rs")],
        &IndexingConfig::default(),
        None,
    )
    .expect("seed index");
    observer
        .batch_execute(&format!(
            "DELETE FROM code_communities;
         INSERT INTO code_communities (
             machine_id, project_id, community_id, member_count, members, representatives,
             internal_edges, cohesion, boundary, member_signature, label_deterministic,
             label, label_source, label_candidates
         ) VALUES (
             '{MACHINE}', '{PROJECT}', 1, 3, ARRAY['a.rs','b.rs','c.rs'], ARRAY['a.rs'],
             3, 0.5, '[]'::jsonb, '1111111111111111', 'Shared Purpose',
             'Shared Purpose', 'deterministic', ARRAY['Candidate Label']
         );
         UPDATE code_indexed_files SET vectors_synced = false, graph_synced = false,
             vector_sync_attempted_at = now(), graph_sync_attempted_at = now();"
        ))
        .expect("seed pending mutations");
    let file = IndexedFile {
        id: observer
            .query_one("SELECT id::text FROM code_indexed_files", &[])
            .expect("file version")
            .get(0),
        file_path: "lib.rs".into(),
        language: observer
            .query_one("SELECT language FROM code_indexed_files", &[])
            .expect("file language")
            .get(0),
        graph_synced: false,
        vectors_synced: false,
    };
    let token = deployment_token(&root);
    let fence = WriteFence::new(&token, 1);
    observer
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 1, 'fixture-secret')",
            &[&token],
        )
        .expect("seed deployment");
    let pool = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-code-index-lease-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool")
        .with_fence(fence.clone()),
    );
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&pool)),
        config,
        home: root.clone(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    });
    let hub = Hub::new(
        &NativeContext {
            database_url: run.url(),
            home: &root,
            fence: Some(&fence),
            family: Some(&family),
            native_families: None,
            clock: None,
        },
        "test index",
    )
    .expect("bind the daemon hub");
    let sync = HubSyncStore::new(hub.sync_hub(), None);
    let sweep = HubSweepStore::new(hub.sync_hub());
    let cleared = Arc::new(AtomicBool::new(false));
    let called = Arc::clone(&cleared);
    let url = run.url().to_owned();
    let key = fence.key();
    let maintenance = HubMaintenanceStore::new(
        hub.sync_hub(),
        None,
        Arc::new(move |_| {
            called.store(true, Ordering::Relaxed);
            let mut observer = connect_readwrite_without_grant(&url).expect("projection observer");
            let free: bool = observer
                .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&key])
                .expect("check projection lock")
                .get(0);
            assert!(free, "projection held the lease fence");
            Err("fixture projection refusal".into())
        }),
    );
    let enrichment = hub.sync_hub();
    let live = authority == Authority::Live;
    match authority {
        Authority::Revoked => pool.revoke_fence(),
        Authority::Superseded | Authority::Rebound => {
            observer
                .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                .expect("advance epoch");
            if authority == Authority::Rebound {
                pool.rebind_fence(WriteFence::new(&token, 2));
            }
        }
        Authority::Live => {}
    }
    let mut failures = Vec::new();
    macro_rules! mutation {
        ($name:literal, $sql:literal, $call:expr) => {{
            let before: String = observer.query_one($sql, &[]).expect("before").get(0);
            let result = $call;
            let after: String = observer.query_one($sql, &[]).expect("after").get(0);
            if (before != after) != live || result.is_ok() != live {
                failures.push($name);
            }
        }};
    }
    mutation!(
        "vector requeue",
        "SELECT to_jsonb(f)::text FROM code_indexed_files f",
        sync.requeue_vector(&file.id)
    );
    mutation!(
        "graph requeue",
        "SELECT to_jsonb(f)::text FROM code_indexed_files f",
        sync.requeue_graph(&file.id)
    );
    mutation!(
        "vector attempted",
        "SELECT to_jsonb(f)::text FROM code_indexed_files f",
        sync.mark_vector_attempted(&file.id)
    );
    mutation!(
        "graph attempted",
        "SELECT to_jsonb(f)::text FROM code_indexed_files f",
        sync.mark_graph_attempted(&file.id)
    );
    mutation!(
        "graph synced",
        "SELECT to_jsonb(f)::text FROM code_indexed_files f",
        sync.mark_graph_synced(&file)
    );
    observer
        .batch_execute(
            "UPDATE code_indexed_files SET graph_synced = true, vectors_synced = true,
            graph_sync_attempted_at = now(), vector_sync_attempted_at = now()",
        )
        .expect("seed completed projections");
    mutation!(
        "graph reset",
        "SELECT to_jsonb(f)::text FROM code_indexed_files f",
        hub.sync_hub()
            .with(|conn, _| reset_graph_sync_for_project(conn, PROJECT))
    );
    mutation!(
        "vector reset",
        "SELECT to_jsonb(f)::text FROM code_indexed_files f",
        hub.sync_hub()
            .with(|conn, _| reset_vectors_sync_for_project(conn, PROJECT))
    );
    observer
        .execute(
            "INSERT INTO code_overlay_pins (machine_id, overlay_project_id, file_path,
            source_project_id, content_hash, graph_projected, graph_attempted_at)
         SELECT $1::text::uuid, $2::text::uuid, file_path, project_id, content_hash, true, now()
           FROM code_indexed_files",
            &[&MACHINE, &GRAPH],
        )
        .expect("seed a projected overlay pin");
    mutation!(
        "graph pin reset",
        "SELECT to_jsonb(p)::text FROM code_overlay_pins p",
        hub.sync_hub()
            .with(|conn, machine| reset_pin_graph_projection(conn, machine, GRAPH))
    );
    observer
        .batch_execute("DELETE FROM code_overlay_pins")
        .expect("release fixture pins");
    for failed in [false, true] {
        observer
            .batch_execute("UPDATE code_symbols SET summary = NULL, summary_attempted_at = NULL")
            .expect("reset summary fixture");
        mutation!(
            "summary",
            "SELECT jsonb_agg(s)::text FROM code_symbols s",
            summarize_project(
                &enrichment,
                PROJECT,
                &root,
                10,
                || true,
                |prompts| {
                    Some(
                        prompts
                            .iter()
                            .map(|_| (!failed).then(|| "Returns the sample value.".into()))
                            .collect(),
                    )
                }
            )
        );
        observer
            .batch_execute(
                "UPDATE code_communities SET labeled_signature = NULL, label_attempted_at = NULL",
            )
            .expect("reset label fixture");
        mutation!(
            "label",
            "SELECT jsonb_agg(c)::text FROM code_communities c",
            label_project(
                &enrichment,
                PROJECT,
                10,
                "fixture",
                || true,
                |prompts| {
                    Some(
                        prompts
                            .iter()
                            .map(|_| {
                                (!failed).then(|| {
                                    json!({"name":"Shared Purpose","rationale":"Related files"})
                                        .as_object()
                                        .unwrap()
                                        .clone()
                                })
                            })
                            .collect(),
                    )
                }
            )
        );
    }
    mutation!(
        "adopt graph",
        "SELECT count(*)::text FROM code_indexed_projects",
        sweep.adopt_graph_projects(&[GRAPH.to_owned()])
    );
    mutation!(
        "purge orphan",
        "SELECT count(*)::text FROM code_indexed_projects",
        sweep.purge_orphan(ORPHAN)
    );
    mutation!(
        "cleanup pending",
        "SELECT count(*)::text FROM code_index_projection_cleanup_pending",
        maintenance.reconcile_stale_selector(PROJECT, "missing")
    );
    if cleared.load(Ordering::Relaxed) != live {
        failures.push("projection admission");
    }
    let clear = HubMaintenanceStore::new(hub.sync_hub(), None, Arc::new(|_| Ok(())));
    mutation!(
        "delete reconciled selector",
        "SELECT count(*)::text FROM code_indexed_project_states",
        clear.reconcile_stale_selector(PROJECT, "missing")
    );
    observer.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path, last_indexed_at)
         VALUES ($1::text::uuid,$2::text::uuid,$3,now()) ON CONFLICT DO NOTHING",
        &[&MACHINE, &PROJECT, &root.to_str().expect("root")],
    ).expect("restore selector");
    mutation!(
        "sync missing project",
        "SELECT count(*)::text FROM code_indexed_project_states",
        sync.purge_missing_project(PROJECT, &root)
    );
    observer.execute(
        "INSERT INTO code_indexed_project_states (machine_id, project_id, root_path, last_indexed_at)
         VALUES ($1::text::uuid,$2::text::uuid,$3,now()) ON CONFLICT DO NOTHING",
        &[&MACHINE, &PROJECT, &root.to_str().expect("root")],
    ).expect("restore selector");
    mutation!(
        "maintenance missing project",
        "SELECT count(*)::text FROM code_indexed_project_states",
        maintenance.purge_missing_project(PROJECT)
    );
    assert!(
        failures.is_empty(),
        "unexpected mutation results for {authority:?}: {failures:?}"
    );
}
