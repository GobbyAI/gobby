//! The edit trigger end to end against a run database on the isolated test hub: a notified
//! file of a registered checkout reaches the hub machine's index after one registered tick,
//! edits notified while a queued whole-tree run is in flight are indexed after it, and the
//! registered step runs its batches under the published settings.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_code::node::hub::job_trigger::index_files;
use gobby_codeindex::jobs::native::trigger_step;
use gobby_codeindex::jobs::trigger::{Batch, EditTrigger, RunResult};
use gobby_core::config::IndexingConfig;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::periodic::{NativeContext, NativeOutcome, NativeStep, NativeStop};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const OWNER: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";
const PROJECT: &str = "5c4b3a29-1807-4f6e-8d5c-4b3a29180716";

/// Runs `body` in a child process whose `GOBBY_HOME` is a temporary directory, so a batch
/// looks for queued work there and never under the installed home.
fn with_gobby_home(test: &str, body: impl FnOnce(&Path)) {
    const CHILD: &str = "JOB_TRIGGER_TEST_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        let home = PathBuf::from(std::env::var_os("GOBBY_HOME").expect("the child's home"));
        std::fs::write(home.join(CHILD), "").expect("mark the child as run");
        return body(&home);
    }
    let home = tempfile::tempdir().expect("gobby home");
    let status = Command::new(std::env::current_exe().expect("test binary"))
        .args([test, "--exact", "--nocapture"])
        .env(CHILD, test)
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_NATIVE_BIN_DIR", home.path().join("bin"))
        .status()
        .expect("run the isolated test");
    assert!(status.success(), "{test} failed in its isolated process");
    assert!(home.path().join(CHILD).exists(), "no test is named {test}");
}

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent");
    std::fs::write(path, contents).expect("write file");
}

/// A run database and one checkout registered on the hub machine.
struct Hub {
    run: RunDatabase,
    root: PathBuf,
    _checkout: tempfile::TempDir,
}

impl Hub {
    fn new() -> Self {
        let base = database_url_for_tests().expect("isolated DATABASE_URL");
        let guard = check_test_hub(Some(&base), &|name| std::env::var(name).ok(), None)
            .expect("guarded test hub");
        let run = start_run_database(&guard).expect("run database");
        let mut conn = connect_readwrite_without_grant(run.url()).expect("fixture database");
        gobby_core::schema::SchemaRunner::new(&mut conn, "public")
            .expect("schema runner")
            .with_catalog_lock_wait(
                gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                gobby_core::schema::SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            )
            .apply()
            .expect("apply schema");

        let checkout = tempfile::tempdir().expect("checkout");
        let root = checkout.path().canonicalize().expect("canonical root");
        write(
            &root,
            ".gobby/project.json",
            &format!("{{\"id\": \"{PROJECT}\"}}"),
        );
        let root_text = root.to_str().expect("utf-8 root");
        conn.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{OWNER}', 'job-trigger@example.invalid', 'fixture', 'fixture');
             INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'job-trigger');
             INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ('{MACHINE}', '{PROJECT}', '{root_text}');"
        ))
        .expect("registered checkout");
        Self {
            run,
            root,
            _checkout: checkout,
        }
    }

    /// The hub machine's selected source files.
    fn selected(&self) -> Vec<String> {
        connect_readwrite_without_grant(self.run.url())
            .expect("fixture database")
            .query(
                "SELECT file_path FROM code_indexed_file_states
                 WHERE machine_id::text = $1 AND project_id::text = $2
                   AND file_path LIKE '%.rs'
                 ORDER BY file_path",
                &[&MACHINE, &PROJECT],
            )
            .expect("file states")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    /// Publishes `values` as the active configuration of the deployment at `home`.
    fn publish(&self, home: &Path, values: &Value) {
        let state = json!({
            "desired_values": {}, "active_values": values,
            "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
            "desired_bindings": {}, "active_bindings": {}
        });
        connect_readwrite_without_grant(self.run.url())
            .expect("fixture database")
            .execute(
                "INSERT INTO config_active_state (deployment_token, revision, state)
                 VALUES ($1, 1, $2::text::jsonb)",
                &[
                    &gobby_core::grant::deployment_token(home),
                    &state.to_string(),
                ],
            )
            .expect("publish the configuration");
    }

    /// The registered step over `trigger`, built from a lease on this hub at `home`.
    fn step(&self, home: &Path, trigger: &Arc<EditTrigger>) -> Arc<dyn NativeStep> {
        self.fenced_step(home, trigger).0
    }

    fn fenced_step(
        &self,
        home: &Path,
        trigger: &Arc<EditTrigger>,
    ) -> (Arc<dyn NativeStep>, Arc<Pool>) {
        let (family, fence) = self.lease(home, trigger);
        let step = trigger_step(&NativeContext {
            database_url: self.run.url(),
            home,
            fence: Some(&fence),
            family: Some(&family),
            native_families: None,
            clock: None,
        })
        .expect("a lease with the shared trigger builds the step");
        (step, family.serve_pool().expect("fixture pool"))
    }

    fn lease(&self, home: &Path, trigger: &Arc<EditTrigger>) -> (FamilyContext, WriteFence) {
        let token = gobby_core::grant::deployment_token(home);
        let fence = WriteFence::new(&token, 1);
        connect_readwrite_without_grant(self.run.url())
            .expect("fixture database")
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, 1, 'fixture-secret')",
                &[&token],
            )
            .expect("seed lease");
        std::fs::write(home.join("machine_id"), MACHINE).expect("machine id");
        let mut extensions = Extensions::new();
        extensions.insert_shared(Arc::clone(trigger));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let pool = Pool::build(
            self.run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-edit-trigger-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("fixture pool")
        .with_fence(fence.clone());
        let pool = Arc::new(pool);
        let family = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        (family, fence)
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

fn attempt(runtime: &tokio::runtime::Runtime, step: &Arc<dyn NativeStep>) -> NativeOutcome {
    let (_sender, stop) = tokio::sync::watch::channel(false);
    runtime.block_on(step.run(NativeStop(stop)))
}

/// The files the trigger would start now, taken from it.
fn take_pending(trigger: &EditTrigger) -> Vec<PathBuf> {
    let mut files = Vec::new();
    trigger.tick_at(Instant::now(), true, |batch| files.extend(batch.files));
    files
}

// Poll the step while the worker reaches its database barrier. The original
// implementation can return before that happens, so keep observing the worker.
fn wait_for_barrier(
    rt: &tokio::runtime::Runtime,
    run: &mut gobby_core::periodic::NativeFuture,
    timeout: Duration,
    mut blocked: impl FnMut() -> bool,
) -> bool {
    let mut returned = false;
    let until = Instant::now() + timeout;
    while !blocked() {
        assert!(
            Instant::now() < until,
            "worker did not reach the database barrier"
        );
        if returned {
            std::thread::sleep(Duration::from_millis(5));
        } else {
            returned = rt.block_on(async {
                tokio::select! {
                    _ = &mut *run => true,
                    () = tokio::time::sleep(Duration::from_millis(5)) => false,
                }
            });
        }
    }
    returned
}

fn wait_for_batch(hub: &Hub, trigger: &EditTrigger) {
    trigger.notify_file_changed(&hub.root, Path::new("src/edited.rs"));
    let until = Instant::now() + Duration::from_secs(10);
    while take_pending(trigger).is_empty() {
        assert!(Instant::now() < until, "the prior batch never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_notified_edit_reaches_the_index() {
    with_gobby_home("a_notified_edit_reaches_the_index", |_home| {
        let hub = Hub::new();
        write(&hub.root, "src/edited.rs", "pub fn edited() {}\n");
        write(&hub.root, "src/untouched.rs", "pub fn untouched() {}\n");

        let trigger = Arc::new(EditTrigger::new());
        trigger.notify_file_changed(&hub.root, Path::new("src/edited.rs"));
        let url = hub.run.url().to_string();
        let threads = trigger.tick(
            true,
            Arc::new(move |batch: &Batch| -> RunResult {
                index_files(
                    &url,
                    MACHINE,
                    &batch.root,
                    &batch.files,
                    &IndexingConfig::default(),
                    None,
                )
            }),
        );
        assert_eq!(threads.len(), 1, "one tick starts the root's batch");
        for thread in threads {
            thread.join().expect("the run's thread ends cleanly");
        }

        assert_eq!(
            hub.selected(),
            ["src/edited.rs"],
            "the notified file, and only it, is indexed for the hub machine"
        );
    });
}

/// An in-process whole-tree run has no 30 s kill, so a root's batch can stay in flight for the
/// whole run. One edit arrives before that run reads the tree and one after it, both while the
/// batch is in flight; the next batch carries both.
#[test]
fn edits_notified_during_a_queued_whole_tree_run_are_indexed_after_it() {
    with_gobby_home(
        "edits_notified_during_a_queued_whole_tree_run_are_indexed_after_it",
        |home| {
            let hub = Hub::new();
            write(&hub.root, "src/edited.rs", "pub fn edited() {}\n");
            write(&hub.root, "src/untouched.rs", "pub fn untouched() {}\n");
            let queue = home.join("code-index-pending").join(PROJECT);
            std::fs::create_dir_all(&queue).expect("queue dir");
            let marker = queue.join("batch-whole-tree.json");
            std::fs::write(
                &marker,
                json!({"scope": "whole_tree", "path_filter": null, "full": false}).to_string(),
            )
            .expect("queue a whole-tree run");

            let trigger = Arc::new(EditTrigger::new());
            trigger.notify_file_changed(&hub.root, Path::new("src/edited.rs"));
            let batches = Arc::new(Mutex::new(Vec::new()));
            let run = {
                let (url, batches) = (hub.run.url().to_string(), Arc::clone(&batches));
                let (notifier, first) = (Arc::clone(&trigger), AtomicBool::new(true));
                Arc::new(move |batch: &Batch| -> RunResult {
                    batches.lock().unwrap().push(batch.files.clone());
                    let first = first.swap(false, Ordering::SeqCst);
                    let edit = |name: &str| {
                        write(&batch.root, name, "pub fn arrived() {}\n");
                        notifier.notify_file_changed(&batch.root, Path::new(name));
                    };
                    if first {
                        edit("src/early.rs");
                    }
                    let result = index_files(
                        &url,
                        MACHINE,
                        &batch.root,
                        &batch.files,
                        &IndexingConfig::default(),
                        None,
                    );
                    if first {
                        edit("src/late.rs");
                        assert!(
                            take_pending(&notifier).is_empty(),
                            "a root with a run in flight starts no second one"
                        );
                    }
                    result
                })
            };

            for thread in trigger.tick(true, Arc::clone(&run)) {
                thread.join().expect("the whole-tree batch ends cleanly");
            }
            let after_whole_tree = hub.selected();
            assert!(
                after_whole_tree.contains(&"src/untouched.rs".to_string()),
                "the batch ran the queued whole-tree run: {after_whole_tree:?}"
            );
            assert!(!marker.exists(), "a finished whole-tree run is settled");
            assert!(
                !after_whole_tree.contains(&"src/late.rs".to_string()),
                "the last edit arrived after the run read the tree"
            );

            for thread in trigger.tick(true, run) {
                thread.join().expect("the next batch ends cleanly");
            }
            assert_eq!(
                *batches.lock().unwrap(),
                [
                    vec![PathBuf::from("src/edited.rs")],
                    vec![PathBuf::from("src/early.rs"), PathBuf::from("src/late.rs")],
                ],
                "both edits that arrived during the run are in the next batch"
            );
            assert_eq!(
                hub.selected(),
                [
                    "src/early.rs",
                    "src/edited.rs",
                    "src/late.rs",
                    "src/untouched.rs"
                ],
                "no edit is lost"
            );
            assert!(take_pending(&trigger).is_empty(), "nothing is left pending");
        },
    );
}

#[test]
fn losing_the_lease_at_a_file_lock_prevents_the_edit_write() {
    with_gobby_home(
        "losing_the_lease_at_a_file_lock_prevents_the_edit_write",
        |home| {
            lose_lease_during_edit(home, false);
        },
    );
}

#[cfg(unix)]
#[test]
fn successor_skips_sync_while_the_previous_pass_owns_the_slot() {
    use gobby_codeindex::jobs::native::sync_step;
    use std::os::unix::fs::PermissionsExt;

    with_gobby_home(
        "successor_skips_sync_while_the_previous_pass_owns_the_slot",
        |home| {
            let hub = Hub::new();
            hub.publish(
                home,
                &json!({
                    "code_index.enabled": true,
                    "code_index.graph_enabled": true,
                    "code_index.embedding_enabled": false,
                    "code_index.sync_worker_concurrency": 1,
                    "code_index.sync_worker_batch_size": 1
                }),
            );
            let trigger = Arc::new(EditTrigger::new());
            let (family, fence) = hub.lease(home, &trigger);
            let build = |fence: &WriteFence| {
                sync_step(&NativeContext {
                    database_url: hub.run.url(),
                    home,
                    fence: Some(fence),
                    family: Some(&family),
                    native_families: None,
                    clock: None,
                })
                .expect("build the native sync step")
            };
            let bin = home.join("bin");
            let binary = bin.join("gcode");
            write(
                &bin,
                "gcode",
                r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
if mkdir first 2>/dev/null; then
    while [ ! -e release ]; do sleep 0.02; done
else
    touch overlap
fi
echo '{}'
"#,
            );
            std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755))
                .expect("make the isolated child executable");
            let old = build(&fence);
            write(&hub.root, "src/one.rs", "pub fn one() {}\n");
            write(&hub.root, "src/two.rs", "pub fn two() {}\n");
            index_files(
                hub.run.url(),
                MACHINE,
                &hub.root,
                &[PathBuf::from("src/one.rs"), PathBuf::from("src/two.rs")],
                &IndexingConfig::default(),
                None,
            )
            .expect("seed two pending graph versions");
            let rt = runtime();
            let (_stopper, stop) = tokio::sync::watch::channel(false);
            let mut run = old.run(NativeStop(stop));
            let until = Instant::now() + Duration::from_secs(10);
            while !bin.join("first").exists() {
                assert!(
                    Instant::now() < until,
                    "the first pass never reached its child"
                );
                rt.block_on(async {
                    tokio::select! {
                        result = &mut run => panic!("early first pass result: {result:?}"),
                        () = tokio::time::sleep(Duration::from_millis(5)) => {}
                    }
                });
            }
            let mut conn =
                connect_readwrite_without_grant(hub.run.url()).expect("fixture database");
            let mut lease = conn.transaction().expect("start successor transaction");
            let free: bool = lease
                .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&fence.key()])
                .expect("check the fence while the child runs")
                .get(0);
            assert!(free, "old pass held the fence across an external call");
            lease
                .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                .expect("supersede the lease");
            lease.commit().expect("commit successor lease");
            let next = WriteFence::new(fence.token(), 2);
            family
                .serve_pool()
                .expect("fixture pool")
                .rebind_fence(next.clone());
            let successor = build(&next);
            let result = attempt(&rt, &successor);
            let attempts: i64 = conn
                .query_one(
                    "SELECT count(*) FROM code_indexed_files
                     WHERE graph_sync_attempted_at IS NOT NULL",
                    &[],
                )
                .expect("count attempted versions")
                .get(0);
            std::fs::write(bin.join("release"), "").expect("allow the old child to exit");
            rt.block_on(run);
            assert!(
                !bin.join("overlap").exists(),
                "a successor started another graph child"
            );
            assert_eq!(attempts, 1, "the successor made a second write");
            assert!(
                result.ok && result.count.is_none(),
                "successor must report a skip"
            );
        },
    );
}

#[test]
fn superseded_after_partition_cannot_commit_community_changes() {
    with_gobby_home(
        "superseded_after_partition_cannot_commit_community_changes",
        |home| {
            let hub = Hub::new();
            hub.publish(home, &json!({}));
            write(&hub.root, "src/edited.rs", "pub fn edited() {}\n");
            let trigger = Arc::new(EditTrigger::new());
            let (step, _) = hub.fenced_step(home, &trigger);
            let mut conn =
                connect_readwrite_without_grant(hub.run.url()).expect("fixture database");
            let mut lock = conn.transaction().expect("hold the community read");
            // The refresh takes the project row lock, builds its partition, then
            // reads the prior communities. Earlier file and stats commits can finish.
            lock.batch_execute("LOCK TABLE code_communities IN ACCESS EXCLUSIVE MODE")
                .expect("block the prior community read");
            trigger.notify_file_changed(&hub.root, Path::new("src/edited.rs"));
            let rt = runtime();
            let (_stopper, stop) = tokio::sync::watch::channel(false);
            let mut run = step.run(NativeStop(stop));
            let returned = wait_for_barrier(&rt, &mut run, Duration::from_secs(10), || {
                lock.query_one(
                    "SELECT EXISTS (
                   SELECT 1 FROM pg_locks l JOIN pg_stat_activity a ON l.pid = a.pid
                   WHERE l.relation = 'code_communities'::regclass AND NOT l.granted
                     AND l.mode = 'AccessShareLock' AND a.query LIKE '%FROM code_communities%')",
                    &[],
                )
                .expect("observe the prior community read")
                .get(0)
            });
            assert_eq!(
                hub.selected(),
                ["src/edited.rs"],
                "the earlier file transaction committed"
            );
            let token = gobby_core::grant::deployment_token(home);
            let free: bool = lock
                .query_one(
                    "SELECT pg_try_advisory_xact_lock($1)",
                    &[&WriteFence::new(&token, 1).key()],
                )
                .expect("check successor access during the read")
                .get(0);
            assert!(free, "the fence was held across the partition read");
            lock.execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                .expect("supersede before the community write");
            lock.commit().expect("release the prior community read");
            if !returned {
                rt.block_on(run);
            }
            wait_for_batch(&hub, &trigger);
            let writes: i64 = conn
                .query_one(
                    "SELECT count(*) FROM code_indexed_project_states
             WHERE community_input_digest IS NOT NULL OR partition_signature IS NOT NULL",
                    &[],
                )
                .expect("read persisted partition state")
                .get(0);
            assert_eq!(writes, 0, "the old lease committed a community replacement");
        },
    );
}

#[test]
fn revoking_the_pool_at_a_file_lock_prevents_the_edit_write() {
    with_gobby_home(
        "revoking_the_pool_at_a_file_lock_prevents_the_edit_write",
        |home| {
            lose_lease_during_edit(home, true);
        },
    );
}

fn lose_lease_during_edit(home: &Path, revoked: bool) {
    let hub = Hub::new();
    hub.publish(home, &json!({}));
    let file = Path::new("src/edited.rs");
    write(&hub.root, "src/edited.rs", "pub fn edited() {}\n");
    let trigger = Arc::new(EditTrigger::new());
    let (step, pool) = hub.fenced_step(home, &trigger);
    let token = gobby_core::grant::deployment_token(home);
    let mut conn = connect_readwrite_without_grant(hub.run.url()).expect("fixture database");
    // Hold the same file key as the indexer, on a different connection.
    let mut lock_key = |name: &str| -> i64 {
        conn.query_one(
            "SELECT ('x' || left(encode(sha256(convert_to($1, 'UTF8')), 'hex'), 16))::bit(64)::bigint",
            &[&name],
        )
        .expect("derive the index lock key")
        .get(0)
    };
    let key = lock_key(&format!("gcode:index-file:{PROJECT}:src/edited.rs"));
    let project_key = lock_key(&format!("gcode:index:{PROJECT}"));
    conn.query_one("SELECT pg_advisory_lock($1)", &[&key])
        .expect("hold the file");
    trigger.notify_file_changed(&hub.root, file);
    let rt = runtime();
    let (stopper, stop) = tokio::sync::watch::channel(false);
    let mut run = step.run(NativeStop(stop));
    let returned = wait_for_barrier(&rt, &mut run, Duration::from_secs(3), || {
        // The only path in the batch is the held file. The indexer polls
        // its exclusive key on the same connection holding the project key.
        conn
            .query_one(
                "SELECT EXISTS (
                   SELECT 1 FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
                   WHERE l.locktype = 'advisory' AND l.objsubid = 1
                     AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
                     AND l.classid::bigint = (($1::bigint >> 32) & 4294967295)
                     AND l.objid::bigint = ($1::bigint & 4294967295)
                     AND l.mode = 'ShareLock' AND l.granted
                     AND a.query = 'SELECT pg_try_advisory_lock($1)')",
                &[&project_key],
            )
            .expect("observe the worker polling the file under its project lock")
            .get(0)
    });
    let mut lease = conn.transaction().expect("successor transaction");
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        let available: bool = lease
            .query_one(
                "SELECT pg_try_advisory_xact_lock($1)",
                &[&WriteFence::new(&token, 1).key()],
            )
            .expect("check successor access")
            .get(0);
        if available {
            break;
        }
        assert!(
            Instant::now() < until,
            "lease fence held across the file wait"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    if revoked {
        pool.revoke_fence();
    } else {
        lease
            .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
            .expect("rotate the lease");
    }
    lease.commit().expect("finish the transition");
    let _ = stopper.send(true);
    let stopped_early = returned
        || rt.block_on(async {
            tokio::select! {
                biased;
                _ = &mut run => true,
                () = std::future::ready(()) => false,
            }
        });
    conn.query_one("SELECT pg_advisory_unlock($1)", &[&key])
        .expect("release the file");
    if !stopped_early {
        rt.block_on(run);
    }
    wait_for_batch(&hub, &trigger);
    assert!(
        hub.selected().is_empty(),
        "stale edit committed, revoked={revoked}"
    );
    assert!(
        !stopped_early,
        "the edit step returned with an active batch at stop"
    );
}

#[test]
fn the_step_indexes_edits_under_the_published_settings() {
    with_gobby_home(
        "the_step_indexes_edits_under_the_published_settings",
        |home| {
            let hub = Hub::new();
            hub.publish(home, &json!({"indexing.extra_excludes": ["private"]}));
            write(&hub.root, "src/kept.rs", "pub fn kept() {}\n");
            write(&hub.root, "private/hidden.rs", "pub fn hidden() {}\n");
            let trigger = Arc::new(EditTrigger::new());
            let runtime = runtime();
            let step = hub.step(home, &trigger);

            trigger.notify_file_changed(&hub.root, Path::new("private/hidden.rs"));
            trigger.notify_file_changed(&hub.root, Path::new("src/kept.rs"));
            let outcome = attempt(&runtime, &step);
            assert!(outcome.ok, "{outcome:?}");

            // The step does not wait for its batch. A root starts another one only once the
            // first has ended, so a new notice that can start marks the end.
            trigger.notify_file_changed(&hub.root, Path::new("src/kept.rs"));
            let deadline = Instant::now() + Duration::from_secs(60);
            while take_pending(&trigger).is_empty() {
                assert!(Instant::now() < deadline, "the step's batch never ended");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(
                hub.selected(),
                ["src/kept.rs"],
                "the step indexed the edit and left out the file the operator excludes"
            );
        },
    );
}

#[test]
fn the_step_keeps_edits_without_settings_and_drops_them_when_disabled() {
    with_gobby_home(
        "the_step_keeps_edits_without_settings_and_drops_them_when_disabled",
        |home| {
            let hub = Hub::new();
            write(&hub.root, "src/edited.rs", "pub fn edited() {}\n");
            let trigger = Arc::new(EditTrigger::new());
            let runtime = runtime();
            let step = hub.step(home, &trigger);

            let idle = attempt(&runtime, &step);
            assert!(idle.ok, "with no edit the step reads no settings: {idle:?}");

            trigger.notify_file_changed(&hub.root, Path::new("src/edited.rs"));
            let unpublished = attempt(&runtime, &step);
            assert!(
                !unpublished.ok,
                "an edit without published settings is a failed attempt: {unpublished:?}"
            );
            let kept = Batch {
                root: hub.root.clone(),
                files: take_pending(&trigger),
            };
            assert_eq!(
                kept.files,
                [PathBuf::from("src/edited.rs")],
                "the edit waits for the next attempt"
            );
            trigger.finish_at(Instant::now(), kept, Ok(Vec::new()));

            hub.publish(home, &json!({"code_index.enabled": false}));
            trigger.notify_file_changed(&hub.root, Path::new("src/edited.rs"));
            let disabled = attempt(&runtime, &step);
            assert!(disabled.ok, "{disabled:?}");
            assert!(
                take_pending(&trigger).is_empty(),
                "a disabled index drops the edit"
            );
            assert!(hub.selected().is_empty(), "nothing was indexed");
        },
    );
}
