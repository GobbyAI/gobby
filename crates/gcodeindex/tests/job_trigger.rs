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
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let step = trigger_step(&NativeContext {
            database_url: self.run.url(),
            home,
            fence: Some(&fence),
            family: Some(&family),
            native_families: None,
            clock: None,
        })
        .expect("a lease with the shared trigger builds the step");
        (step, pool)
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
            for revoked in [false, true] {
                let hub = Hub::new();
                hub.publish(home, &json!({}));
                let file = Path::new("src/edited.rs");
                write(&hub.root, "src/edited.rs", "pub fn edited() {}\n");
                let trigger = Arc::new(EditTrigger::new());
                let (step, pool) = hub.fenced_step(home, &trigger);
                let token = gobby_core::grant::deployment_token(home);
                let mut conn =
                    connect_readwrite_without_grant(hub.run.url()).expect("fixture database");
                // Hold the same file key as the indexer, on a different connection.
                let key: i64 = conn
                .query_one(
                    "SELECT ('x' || left(encode(sha256(convert_to($1, 'UTF8')), 'hex'), 16))::bit(64)::bigint",
                    &[&format!("gcode:index-file:{PROJECT}:src/edited.rs")],
                )
                .expect("derive the file key")
                .get(0);
                conn.query_one("SELECT pg_advisory_lock($1)", &[&key])
                    .expect("hold the file");
                trigger.notify_file_changed(&hub.root, file);
                let rt = runtime();
                let (_stopper, stop) = tokio::sync::watch::channel(false);
                let mut run = step.run(NativeStop(stop));
                let mut returned = false;
                let until = Instant::now() + Duration::from_secs(3);
                loop {
                    if !returned {
                        returned = rt.block_on(async {
                            tokio::select! {
                                _ = &mut run => true,
                                () = tokio::time::sleep(Duration::from_millis(5)) => false,
                            }
                        });
                    }
                    let waiting: bool = conn
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory'
                         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                         AND mode = 'ShareLock' AND granted AND pid <> pg_backend_pid())",
                        &[],
                    )
                    .expect("check the worker's shared project lock")
                    .get(0);
                    if waiting {
                        break;
                    }
                    assert!(
                        Instant::now() < until,
                        "worker never acquired the project lock"
                    );
                }
                let mut lease = conn.transaction().expect("successor transaction");
                let available: bool = lease
                    .query_one(
                        "SELECT pg_try_advisory_xact_lock($1)",
                        &[&WriteFence::new(&token, 1).key()],
                    )
                    .expect("check successor access")
                    .get(0);
                assert!(
                    available,
                    "the worker held the lease fence while waiting for a file"
                );
                if revoked {
                    pool.revoke_fence();
                } else {
                    lease
                        .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                        .expect("rotate the lease");
                }
                lease.commit().expect("finish the transition");
                conn.query_one("SELECT pg_advisory_unlock($1)", &[&key])
                    .expect("release the file");
                if !returned {
                    rt.block_on(run);
                }
                trigger.notify_file_changed(&hub.root, file);
                let until = Instant::now() + Duration::from_secs(10);
                while take_pending(&trigger).is_empty() {
                    assert!(Instant::now() < until, "the old batch never finished");
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(
                    hub.selected().is_empty(),
                    "stale edit committed, revoked={revoked}"
                );
                assert!(!returned, "the edit step returned with an active batch");
            }
        },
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
