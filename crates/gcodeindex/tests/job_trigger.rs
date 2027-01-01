//! The edit trigger end to end against a run database on the isolated test hub: a notified
//! file of a registered checkout reaches the hub machine's index after one registered tick,
//! edits notified while a queued whole-tree run is in flight are indexed after it, and the
//! registered step runs its batches under the published settings.

#[path = "job_trigger/order.rs"]
mod job_trigger_order;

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

use job_trigger_order::{EditLockKeys, wait_for_independent_root};

const MACHINE: &str = "6f0b7a52-3c1e-4c55-9d1e-2b8f1c7d4a01";
const OWNER: &str = "9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d";
const PROJECT: &str = "5c4b3a29-1807-4f6e-8d5c-4b3a29180716";
const OTHER: &str = "5c4b3a29-1807-4f6e-8d5c-4b3a29180719";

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

    /// A second project with its own root and one source file.
    fn register_other(&self) -> PathBuf {
        let root = self.root.join("other");
        write(
            &root,
            ".gobby/project.json",
            &json!({"id":OTHER}).to_string(),
        );
        write(&root, "src/other.rs", "pub fn other() {}\n");
        let mut conn = connect_readwrite_without_grant(self.run.url()).expect("fixture database");
        conn.execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'other')",
            &[&OTHER],
        )
        .expect("register second project");
        conn.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&MACHINE, &OTHER, &root.to_str().unwrap()],
        )
        .expect("register second checkout");
        root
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
    diagnostic: impl FnOnce(bool) -> String,
) -> bool {
    let mut returned = false;
    let until = Instant::now() + timeout;
    while !blocked() {
        if Instant::now() >= until {
            panic!(
                "worker did not reach the database barrier: {}",
                diagnostic(returned)
            );
        }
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
    // test-quality: allow NO_ASSERTION -- interrupt_edit asserts scheduling, batch completion and persistent rows at observed barriers.
    with_gobby_home(
        "losing_the_lease_at_a_file_lock_prevents_the_edit_write",
        |home| {
            interrupt_edit(home, EditInterruption::Superseded);
        },
    );
}

#[cfg(unix)]
#[test]
fn successor_skips_sync_while_the_previous_pass_owns_the_slot() {
    // test-quality: allow NO_ASSERTION -- native_pass_with_active_child asserts child exit, successor exclusion and persisted effects.
    native_pass_with_active_child(
        "successor_skips_sync_while_the_previous_pass_owns_the_slot",
        ChildChange::Successor,
    );
}

#[cfg(unix)]
#[test]
fn superseding_a_sync_lease_ends_its_child_without_stop() {
    // test-quality: allow NO_ASSERTION -- native_pass_with_active_child asserts child exit, successor exclusion and persisted effects.
    native_pass_with_active_child(
        "superseding_a_sync_lease_ends_its_child_without_stop",
        ChildChange::SyncSuperseded,
    );
}

#[cfg(unix)]
#[test]
fn revoking_a_sync_lease_ends_its_child_without_stop() {
    // test-quality: allow NO_ASSERTION -- native_pass_with_active_child asserts child exit, successor exclusion and persisted effects.
    native_pass_with_active_child(
        "revoking_a_sync_lease_ends_its_child_without_stop",
        ChildChange::SyncRevoked,
    );
}

#[cfg(unix)]
#[test]
fn superseding_a_maintenance_lease_ends_its_child_without_stop() {
    // test-quality: allow NO_ASSERTION -- native_pass_with_active_child asserts child exit, successor exclusion and persisted effects.
    native_pass_with_active_child(
        "superseding_a_maintenance_lease_ends_its_child_without_stop",
        ChildChange::MaintenanceSuperseded,
    );
}

#[cfg(unix)]
#[test]
fn revoking_a_maintenance_lease_ends_its_child_without_stop() {
    // test-quality: allow NO_ASSERTION -- native_pass_with_active_child asserts child exit, successor exclusion and persisted effects.
    native_pass_with_active_child(
        "revoking_a_maintenance_lease_ends_its_child_without_stop",
        ChildChange::MaintenanceRevoked,
    );
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq)]
enum ChildChange {
    Successor,
    SyncSuperseded,
    SyncRevoked,
    MaintenanceSuperseded,
    MaintenanceRevoked,
}

#[cfg(unix)]
fn native_pass_with_active_child(test: &str, change: ChildChange) {
    use gobby_codeindex::jobs::native::{maintenance_step, sync_step};
    use std::os::unix::fs::PermissionsExt;

    struct ReleaseOnDrop(PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "");
        }
    }

    with_gobby_home(test, |home| {
        let hub = Hub::new();
        let maintenance = matches!(
            change,
            ChildChange::MaintenanceSuperseded | ChildChange::MaintenanceRevoked
        );
        hub.publish(
            home,
            &json!({
                "code_index.enabled": true,
                "code_index.graph_enabled": true,
                "code_index.embedding_enabled": false,
                "code_index.sync_worker_concurrency": 1,
                "code_index.sync_worker_batch_size": 1,
                "code_index.maintenance_log_file": home.join("maintenance.log")
            }),
        );
        let trigger = Arc::new(EditTrigger::new());
        let (family, fence) = hub.lease(home, &trigger);
        let build = |fence: &WriteFence| {
            let context = NativeContext {
                database_url: hub.run.url(),
                home,
                fence: Some(fence),
                family: Some(&family),
                native_families: None,
                clock: None,
            };
            if maintenance {
                maintenance_step(&context)
            } else {
                sync_step(&context)
            }
            .expect("build the native step")
        };
        let bin = home.join("bin");
        let binary = bin.join("gcode");
        write(
            &bin,
            "gcode",
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
if mkdir first 2>/dev/null; then
    echo "$$" > pid.tmp
    mv pid.tmp child_pid
    while [ -d first ] && [ ! -e release ]; do sleep 0.02; done
    echo 'Error: daemon effective config request failed: daemon could not be reached (connection refused)' >&2
    exit 1
else
    touch overlap
fi
echo '{}'
"#,
        );
        std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755))
            .expect("make the isolated child executable");
        let watchdog = PathBuf::from(
            std::env::var_os("GOBBY_CODE_INDEX_TEST_WATCHDOG")
                .expect("set GOBBY_CODE_INDEX_TEST_WATCHDOG to the candidate gdaemon executable"),
        );
        assert!(
            watchdog.is_absolute() && watchdog.is_file(),
            "candidate watchdog is missing"
        );
        std::os::unix::fs::symlink(watchdog, bin.join("gdaemon"))
            .expect("install the candidate watchdog under the isolated home");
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
        if maintenance {
            gobby_core::capability_signing_key::ensure_capability_signing_key(home)
                .expect("fixture signing context");
            let second = hub.register_other();
            index_files(
                hub.run.url(),
                MACHINE,
                &second,
                &[PathBuf::from("src/other.rs")],
                &IndexingConfig::default(),
                None,
            )
            .expect("seed a second maintenance target");
        }
        let rt = runtime();
        let (_stopper, stop) = tokio::sync::watch::channel(false);
        let mut run = old.run(NativeStop(stop));
        let release = ReleaseOnDrop(bin.join("release"));
        let until = Instant::now() + Duration::from_secs(60);
        while !bin.join("child_pid").exists() {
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
        let mut conn = connect_readwrite_without_grant(hub.run.url()).expect("fixture database");
        let mut lease = conn.transaction().expect("start successor transaction");
        let free: bool = lease
            .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&fence.key()])
            .expect("check the fence while the child runs")
            .get(0);
        assert!(free, "old pass held the fence across an external call");
        let snapshot = || -> String {
            let mut observer = connect_readwrite_without_grant(hub.run.url()).expect("observer");
            observer.query_one(
                "SELECT jsonb_build_array(
                   (SELECT jsonb_agg(s ORDER BY project_id) FROM code_indexed_project_states s),
                   (SELECT jsonb_agg(f ORDER BY id) FROM code_indexed_files f),
                   (SELECT jsonb_agg(b ORDER BY id) FROM gobby_agent_auth.principal_bindings b),
                   (SELECT jsonb_agg(p ORDER BY project_id) FROM code_index_projection_cleanup_pending p)
                 )::text", &[]
            ).expect("snapshot maintenance effects").get(0)
        };
        let before = maintenance.then(snapshot);
        if matches!(
            change,
            ChildChange::SyncRevoked | ChildChange::MaintenanceRevoked
        ) {
            family.serve_pool().expect("fixture pool").revoke_fence();
        } else {
            lease
                .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                .expect("supersede the lease");
        }
        lease.commit().expect("commit successor lease");
        if change != ChildChange::Successor {
            let pid = std::fs::read_to_string(bin.join("child_pid"))
                .expect("read child pid")
                .trim()
                .parse::<u32>()
                .expect("child pid");
            let result =
                rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), run).await });
            let alive = gobby_test_support::full_daemon::pid_alive(pid);
            drop(release);
            let result = result.expect("the old pass must end without a stop signal");
            assert!(!alive, "the child survived the end of its lease");
            assert!(
                !result.ok && result.error.as_deref().is_some_and(|e| e.contains("lease")),
                "expected lost lease, got {result:?}"
            );
            assert!(!bin.join("overlap").exists(), "a second child started");
            if let Some(before) = before {
                assert!(
                    snapshot() == before,
                    "maintenance wrote after losing its lease"
                );
                let active: i64 = conn
                    .query_one(
                        "SELECT count(*) FROM gobby_agent_auth.principal_bindings
                     WHERE owner_kind = 'maintenance' AND revoked_at IS NULL",
                        &[],
                    )
                    .expect("read surviving grant count")
                    .get(0);
                assert_eq!(active, 1, "only the first launch may issue a grant");
            }
            return;
        }
        let next = WriteFence::new(fence.token(), 2);
        family
            .serve_pool()
            .expect("fixture pool")
            .rebind_fence(next.clone());
        let successor = build(&next);
        let bounded_attempt = || {
            let (_stopper, stop) = tokio::sync::watch::channel(false);
            rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(3), successor.run(NativeStop(stop)))
                    .await
                    .expect("the successor must report promptly")
            })
        };
        let result = bounded_attempt();
        let attempts: i64 = conn
            .query_one(
                "SELECT count(*) FROM code_indexed_files
                     WHERE graph_sync_attempted_at IS NOT NULL",
                &[],
            )
            .expect("count attempted versions")
            .get(0);
        drop(release);
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .expect("the old pass must end after release")
        });
        let after_failure: i64 = conn
            .query_one(
                "SELECT count(*) FROM code_indexed_files WHERE graph_sync_attempted_at IS NOT NULL",
                &[],
            )
            .expect("check the old attempt after the child failed")
            .get(0);
        assert!(
            !bin.join("overlap").exists(),
            "a successor started another graph child"
        );
        assert_eq!(attempts, 1, "the successor made a second write");
        assert_eq!(
            after_failure, 1,
            "the old pass requeued under the successor's lease"
        );
        assert!(
            result.ok && result.count.is_none(),
            "successor must report a skip"
        );
        let resumed = bounded_attempt();
        assert!(
            resumed.ok && resumed.count.is_some(),
            "the successor still skipped after cleanup"
        );
        assert!(
            bin.join("overlap").exists(),
            "the successor did not take the released slot"
        );
    });
}

#[test]
fn revoked_during_prior_community_read_cannot_commit_community_changes() {
    with_gobby_home(
        "revoked_during_prior_community_read_cannot_commit_community_changes",
        |home| {
            let hub = Hub::new();
            hub.publish(home, &json!({}));
            write(&hub.root, "src/edited.rs", "pub fn edited() {}\n");
            let trigger = Arc::new(EditTrigger::new());
            let (step, pool) = hub.fenced_step(home, &trigger);
            let mut conn =
                connect_readwrite_without_grant(hub.run.url()).expect("fixture database");
            let mut lock = conn.transaction().expect("hold the community read");
            // The final transaction takes the fence before reading the prior rows.
            // The earlier file transaction and the partition build can finish.
            lock.batch_execute("LOCK TABLE code_communities IN ACCESS EXCLUSIVE MODE")
                .expect("block the prior community read");
            trigger.notify_file_changed(&hub.root, Path::new("src/edited.rs"));
            let rt = runtime();
            let (_stopper, stop) = tokio::sync::watch::channel(false);
            let mut run = step.run(NativeStop(stop));
            let returned = wait_for_barrier(
                &rt,
                &mut run,
                Duration::from_secs(10),
                || {
                    lock.query_one(
                        "SELECT EXISTS (
                   SELECT 1 FROM pg_locks l JOIN pg_stat_activity a ON l.pid = a.pid
                   WHERE l.relation = 'code_communities'::regclass AND NOT l.granted
                     AND l.mode = 'RowShareLock' AND a.query LIKE '%FROM code_communities%')",
                        &[],
                    )
                    .expect("observe the prior community read")
                    .get(0)
                },
                |returned| format!("prior community read; driver returned={returned}"),
            );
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
            assert!(!free, "the final transaction must already hold the fence");
            pool.revoke_fence();
            lock.commit().expect("release the prior community read");
            assert!(
                !returned,
                "the step must still be waiting on the prior rows"
            );
            let stopped = rt.block_on(run);
            assert!(
                !stopped.ok
                    && stopped
                        .error
                        .as_deref()
                        .is_some_and(|error| error.contains("lease")),
                "expected local lease loss, got {stopped:?}"
            );
            wait_for_batch(&hub, &trigger);
            let writes: i64 = conn
                .query_one(
                    "SELECT (SELECT count(*) FROM code_indexed_project_states
             WHERE community_input_digest IS NOT NULL OR partition_signature IS NOT NULL)
             + (SELECT count(*) FROM code_communities)",
                    &[],
                )
                .expect("read persisted partition state")
                .get(0);
            assert_eq!(
                writes, 0,
                "the revoked lease committed a community replacement"
            );
        },
    );
}

#[test]
fn revoking_the_pool_at_a_file_lock_prevents_the_edit_write() {
    // test-quality: allow NO_ASSERTION -- interrupt_edit asserts scheduling, batch completion and persistent rows at observed barriers.
    with_gobby_home(
        "revoking_the_pool_at_a_file_lock_prevents_the_edit_write",
        |home| {
            interrupt_edit(home, EditInterruption::Revoked);
        },
    );
}

#[test]
fn stopping_a_live_lease_waits_for_the_locked_edit_batch() {
    // test-quality: allow NO_ASSERTION -- interrupt_edit asserts scheduling, batch completion and persistent rows at observed barriers.
    with_gobby_home(
        "stopping_a_live_lease_waits_for_the_locked_edit_batch",
        |home| {
            interrupt_edit(home, EditInterruption::Stopped);
        },
    );
}

#[test]
fn a_ready_root_starts_while_another_root_waits_for_a_file() {
    // test-quality: allow NO_ASSERTION -- interrupt_edit asserts scheduling, batch completion and persistent rows at observed barriers.
    with_gobby_home(
        "a_ready_root_starts_while_another_root_waits_for_a_file",
        |home| {
            interrupt_edit(home, EditInterruption::IndependentRoot);
        },
    );
}

#[test]
fn disabling_edits_during_a_batch_prevents_another_start() {
    // test-quality: allow NO_ASSERTION -- interrupt_edit asserts scheduling, batch completion and persistent rows at observed barriers.
    with_gobby_home(
        "disabling_edits_during_a_batch_prevents_another_start",
        |home| {
            interrupt_edit(home, EditInterruption::Disabled);
        },
    );
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EditInterruption {
    Superseded,
    OverlaySuperseded,
    OverlayRevoked,
    Revoked,
    Stopped,
    IndependentRoot,
    Disabled,
}

#[test]
fn a_superseded_overlay_cannot_commit_a_tombstone() {
    // test-quality: allow NO_ASSERTION -- interrupt_edit asserts scheduling, batch completion and persistent rows at observed barriers.
    with_gobby_home("a_superseded_overlay_cannot_commit_a_tombstone", |home| {
        interrupt_edit(home, EditInterruption::OverlaySuperseded);
    });
}

#[test]
fn a_revoked_overlay_cannot_commit_a_tombstone() {
    // test-quality: allow NO_ASSERTION -- interrupt_edit asserts scheduling, batch completion and persistent rows at observed barriers.
    with_gobby_home("a_revoked_overlay_cannot_commit_a_tombstone", |home| {
        interrupt_edit(home, EditInterruption::OverlayRevoked);
    });
}

fn overlay(hub: &Hub, root: &Path, file: &Path) -> String {
    let git = |args: &[&str]| {
        let result = Command::new("git")
            .current_dir(&hub.root)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .expect("run fixture git");
        assert!(result.status.success(), "prepare overlay");
        String::from_utf8(result.stdout)
            .expect("git output")
            .trim()
            .to_owned()
    };
    git(&["init", "-q"]);
    git(&["add", "-f", ".gobby/project.json", "src/edited.rs"]);
    git(&["commit", "-qm", "parent"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "overlay",
        root.to_str().expect("root"),
    ]);
    write(
        root,
        ".gobby/isolation.json",
        &json!({
            "parent_project_path": hub.root, "parent_project_id": PROJECT, "base_commit": base,
            "ancestor_checkout_path": hub.root, "ancestor_checkout_identity": PROJECT
        })
        .to_string(),
    );
    write(root, "src/edited.rs", "pub fn changed() {}\n");
    index_files(
        hub.run.url(),
        MACHINE,
        root,
        &[file.to_path_buf()],
        &IndexingConfig::default(),
        None,
    )
    .expect("seed live parent and overlay");
    std::fs::remove_file(root.join(file)).expect("delete the overlay file");
    gobby_code::node::hub::job_trigger::overlay_project_id(root).expect("overlay id")
}

fn edit_barrier_locks(hub: &Hub, keys: &EditLockKeys, notified_at: Option<f64>) -> String {
    let Ok(mut connection) = connect_readwrite_without_grant(hub.run.url()) else {
        return "observer connection unavailable".to_owned();
    };
    let snapshot = connection.query_one(
        "SELECT coalesce(jsonb_agg(to_jsonb(observed))::text, '[]')
         FROM (
           SELECT a.pid, a.state, a.wait_event_type, a.wait_event,
                  extract(epoch FROM a.backend_start - to_timestamp($6)) AS backend_started_s,
                  extract(epoch FROM a.xact_start - to_timestamp($6)) AS transaction_started_s,
                  extract(epoch FROM a.state_change - to_timestamp($6)) AS state_changed_s,
                  pg_blocking_pids(a.pid) AS blockers,
                  l.locktype, l.mode, l.granted,
                  CASE WHEN l.locktype = 'advisory' AND l.objsubid = 1 THEN
                    CASE (l.classid::bigint << 32) | l.objid::bigint
                      WHEN $1 THEN 'first project'
                      WHEN $2 THEN 'first file'
                      WHEN $3 THEN 'second project'
                      WHEN $4 THEN 'second file'
                      WHEN $5 THEN 'lease fence'
                    END
                  END AS fixture_lock
           FROM pg_stat_activity a LEFT JOIN pg_locks l
             ON l.pid = a.pid AND (NOT l.granted OR l.locktype = 'advisory')
           WHERE a.datname = current_database() AND a.pid <> pg_backend_pid()
           ORDER BY l.granted NULLS LAST, a.pid, l.locktype, l.mode
           LIMIT 48
         ) observed",
        &[
            &keys.first_project,
            &keys.first_file,
            &keys.second_project,
            &keys.second_file,
            &keys.fence,
            &notified_at,
        ],
    );
    snapshot.map_or_else(
        |_| "observer snapshot unavailable".to_owned(),
        |row| row.get(0),
    )
}

fn interrupt_edit(home: &Path, interruption: EditInterruption) {
    let hub = Hub::new();
    hub.publish(home, &json!({}));
    let file = Path::new("src/edited.rs");
    write(&hub.root, "src/edited.rs", "pub fn edited() {}\n");
    let temp = tempfile::tempdir().expect("overlay parent");
    let worktree = temp
        .path()
        .canonicalize()
        .expect("canonical root")
        .join("overlay");
    let (root, project) = if matches!(
        interruption,
        EditInterruption::OverlaySuperseded | EditInterruption::OverlayRevoked
    ) {
        (&worktree, overlay(&hub, &worktree, file))
    } else {
        (&hub.root, PROJECT.to_owned())
    };
    let trigger = Arc::new(EditTrigger::new());
    let (step, pool) = hub.fenced_step(home, &trigger);
    let token = gobby_core::grant::deployment_token(home);
    let mut conn = connect_readwrite_without_grant(hub.run.url()).expect("fixture database");
    let second = hub.register_other();
    // Hold the same file key as the indexer, on a different connection.
    let mut lock_key = |name: &str| -> i64 {
        conn.query_one(
            "SELECT ('x' || left(encode(sha256(convert_to($1, 'UTF8')), 'hex'), 16))::bit(64)::bigint",
            &[&name],
        )
        .expect("derive the index lock key")
        .get(0)
    };
    let keys = EditLockKeys {
        first_project: lock_key(&format!("gcode:index:{project}")),
        first_file: lock_key(&format!("gcode:index-file:{project}:src/edited.rs")),
        second_project: lock_key(&format!("gcode:index:{OTHER}")),
        second_file: lock_key(&format!("gcode:index-file:{OTHER}:src/other.rs")),
        fence: WriteFence::new(&token, 1).key(),
    };
    let barrier_diagnostic = |phase: &str, returned: bool, notified_at: Option<f64>| {
        let trigger_ready = trigger.is_ready(Instant::now());
        let locks = edit_barrier_locks(&hub, &keys, notified_at);
        format!(
            "{phase}; interruption={interruption:?}; driver returned={returned}; \
             trigger ready={trigger_ready}; PostgreSQL activity and locks={locks}"
        )
    };
    let snapshot = || -> String {
        let mut conn = connect_readwrite_without_grant(hub.run.url()).expect("selector observer");
        conn.query_one(
            "SELECT coalesce(jsonb_agg(s ORDER BY project_id, file_path)::text, '[]')
             FROM code_indexed_file_states s WHERE file_path = 'src/edited.rs'",
            &[],
        )
        .expect("snapshot file selectors")
        .get(0)
    };
    let before = snapshot();
    if root == &worktree {
        assert!(
            before.contains(&project),
            "fixture must have a live overlay selector"
        );
    }
    conn.query_one("SELECT pg_advisory_lock($1)", &[&keys.first_file])
        .expect("hold the first file");
    let independent = interruption == EditInterruption::IndependentRoot;
    let mut observer = connect_readwrite_without_grant(hub.run.url()).expect("observer");
    if independent {
        conn.query_one("SELECT pg_advisory_lock($1)", &[&keys.second_file])
            .expect("hold the second file until both workers are observed");
    }
    trigger.notify_file_changed(root, file);
    let rt = runtime();
    let (stopper, stop) = tokio::sync::watch::channel(false);
    let mut run = step.run(NativeStop(stop));
    let mut first_pid = None;
    let returned = wait_for_barrier(
        &rt,
        &mut run,
        Duration::from_secs(3),
        || {
            // The only path in the batch is the held file. The indexer polls
            // its exclusive key on the same connection holding the project key.
            first_pid = conn
            .query_opt(
                "SELECT l.pid FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
                   WHERE l.locktype = 'advisory' AND l.objsubid = 1
                     AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
                     AND l.classid::bigint = (($1::bigint >> 32) & 4294967295)
                     AND l.objid::bigint = ($1::bigint & 4294967295)
                     AND l.mode = 'ShareLock' AND l.granted
                     AND a.query = 'SELECT pg_try_advisory_lock($1)'",
                &[&keys.first_project],
            )
            .expect("observe the worker polling the file under its project lock")
            .map(|row| row.get::<_, i32>(0));
            first_pid.is_some()
        },
        |returned| barrier_diagnostic("first root polling its held file lock", returned, None),
    );
    let first_wait_observed = Instant::now();
    let mut lease = conn.transaction().expect("successor transaction");
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        let available: bool = lease
            .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&keys.fence])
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
    match interruption {
        EditInterruption::Revoked | EditInterruption::OverlayRevoked => pool.revoke_fence(),
        EditInterruption::Superseded | EditInterruption::OverlaySuperseded => {
            lease
                .execute("UPDATE deployment_runtime SET fencing_epoch = 2", &[])
                .expect("rotate the lease");
        }
        EditInterruption::Disabled => {
            lease
                .execute(
                    "UPDATE config_active_state SET revision = revision + 1,
                 state = jsonb_set(state, '{active_values,code_index.enabled}', 'false')",
                    &[],
                )
                .expect("disable edits mid-batch");
        }
        EditInterruption::Stopped | EditInterruption::IndependentRoot => {}
    }
    lease.commit().expect("finish the transition");
    if interruption == EditInterruption::Stopped {
        let _ = stopper.send(true);
    }
    if independent {
        assert!(
            !returned,
            "the edit driver exited before the second notification"
        );
        let first_pid = first_pid.expect("original first worker");
        let notified_at = observer
            .query_one("SELECT extract(epoch FROM clock_timestamp())::float8", &[])
            .expect("read the database clock before the second notify")
            .get(0);
        wait_for_independent_root(
            &rt,
            &mut run,
            || {
                let row = observer
                    .query_one(
                        "SELECT coalesce(bool_or(pid = $1 AND lock_key = $2), false),
                                coalesce(bool_or(lock_key = $3), false),
                                EXISTS (SELECT 1 FROM code_indexed_file_states
                                        WHERE project_id::text = $4 AND file_path = 'src/other.rs')
                           FROM (SELECT pid, (classid::bigint << 32) | objid::bigint AS lock_key
                                   FROM pg_locks
                                  WHERE locktype = 'advisory' AND objsubid = 1
                                    AND database = (SELECT oid FROM pg_database
                                                     WHERE datname = current_database())
                                    AND mode = 'ShareLock' AND granted) locks",
                        &[
                            &first_pid,
                            &keys.first_project,
                            &keys.second_project,
                            &OTHER,
                        ],
                    )
                    .expect("observe both workers in the same lock snapshot");
                (row.get(0), row.get(1), row.get(2))
            },
            || {
                let released: bool = conn
                    .query_one("SELECT pg_advisory_unlock($1)", &[&keys.second_file])
                    .expect("release only the second file")
                    .get(0);
                assert!(
                    released,
                    "the fixture must hold the second file until overlap"
                );
            },
            || trigger.notify_file_changed(&second, Path::new("src/other.rs")),
            |phase, returned| {
                format!(
                    "{}; original first pid={first_pid}",
                    barrier_diagnostic(phase, returned, Some(notified_at))
                )
            },
        );
    } else {
        trigger.notify_file_changed(&second, Path::new("src/other.rs"));
    }
    let mut indexed_other = || -> bool {
        observer
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM code_indexed_file_states
              WHERE project_id::text = $1 AND file_path = 'src/other.rs')",
                &[&OTHER],
            )
            .expect("observe the second root")
            .get(0)
    };
    let mut early = returned;
    if !returned && !independent {
        if interruption == EditInterruption::Disabled {
            early = wait_for_barrier(
                &rt,
                &mut run,
                Duration::from_secs(3),
                || !trigger.is_ready(Instant::now()),
                |returned| {
                    barrier_diagnostic("disabled trigger clearing pending edits", returned, None)
                },
            );
        } else {
            early = rt.block_on(async {
                tokio::select! {
                    biased;
                    _ = &mut run => true,
                    () = std::future::ready(()) => false,
                }
            });
        }
    }
    let started_while_locked = indexed_other();
    conn.query_one("SELECT pg_advisory_unlock($1)", &[&keys.first_file])
        .expect("release the file");
    let first_file_held_since_observation = first_wait_observed.elapsed();
    let outcome = (!early).then(|| {
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .expect("the edit run must finish after the file unlocks")
        })
    });
    let finished: bool = conn
        .query_one(
            "SELECT pg_try_advisory_xact_lock($1)",
            &[&keys.first_project],
        )
        .expect("check that the worker released its project lock")
        .get(0);
    if !independent {
        wait_for_batch(&hub, &trigger);
    }
    assert!(
        !early,
        "the edit step returned with an active batch at {interruption:?}"
    );
    assert!(
        finished,
        "a worker still held the project lock after {interruption:?}"
    );
    let outcome = outcome.unwrap();
    let permitted = independent;
    assert_eq!(
        started_while_locked, permitted,
        "second start at {interruption:?}"
    );
    assert_eq!(
        indexed_other(),
        permitted,
        "second root after {interruption:?}"
    );
    if permitted || interruption == EditInterruption::Disabled {
        assert!(outcome.ok, "{outcome:?}");
        let retry_deadline = Instant::now() + Duration::from_secs(10);
        let retry_pending =
            independent && hub.selected().is_empty() && trigger.is_ready(retry_deadline);
        if independent {
            eprintln!(
                "first file released {first_file_held_since_observation:?} after observing its worker waiting; retry pending={retry_pending}"
            );
        }
        if retry_pending {
            // The original worker may yield after its brief file-lock wait.
            // Let the queued retry run without sending another notification.
            while !trigger.is_ready(Instant::now()) {
                assert!(
                    Instant::now() < retry_deadline,
                    "busy retry never became ready"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let retry = rt.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(10),
                    step.run(NativeStop(stopper.subscribe())),
                )
                .await
                .expect("the busy retry must finish after the file unlocks")
            });
            assert!(retry.ok, "{retry:?}");
        }
        assert_eq!(
            hub.selected(),
            ["src/edited.rs"],
            "first file released {first_file_held_since_observation:?} after observing its worker waiting; retry pending={retry_pending}"
        );
    } else {
        assert_eq!(snapshot(), before, "edit committed after {interruption:?}");
        if interruption != EditInterruption::Stopped {
            assert!(
                !outcome.ok
                    && outcome
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("lease")),
                "expected a lost lease outcome, got {outcome:?}"
            );
        }
    }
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
