use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings, Transaction},
    schema::{SchemaRunner, schema_identity},
    session_variables::SessionVariableMutation,
};
use gobby_sessions::{hook_rows::HookMutationScope, mutate::update_status_in};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::json;
use uuid::Uuid;

use crate::front_door::hook_execution::lanes::LaneShellLedger;

use super::{
    BackgroundReceipt, ShellCheckout, ShellEdits, ShellWriteLedger, background_receipt,
    execution_id,
    job_tree::{self, JobProcess, JobProcesses, JobTree},
    select_checkout,
    store::{self, Begin, Binding, Digests, OwnedPath, Record, Store},
};

#[cfg(unix)]
#[test]
fn shell_status_timeout_respects_the_receipt_settlement_budget() {
    let now = std::time::Instant::now();
    let cap = std::time::Duration::from_secs(10);
    let remaining = std::time::Duration::from_millis(350);

    assert_eq!(super::shell_status_timeout(None, now), cap);
    assert_eq!(super::shell_status_timeout(Some(now + cap * 2), now), cap);
    assert_eq!(
        super::shell_status_timeout(Some(now + remaining), now),
        remaining,
    );
    assert_eq!(
        super::shell_status_timeout(Some(now), now),
        std::time::Duration::ZERO,
    );
}

#[cfg(unix)]
#[tokio::test]
async fn shell_scan_cutoff_carries_status_and_fingerprint_timings() -> anyhow::Result<()> {
    let checkout = tempfile::tempdir()?;
    let root = checkout.path().canonicalize()?;
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&root)
        .status()?;
    assert!(git.success());
    std::fs::write(root.join("untracked"), b"content")?;

    let cutoff = std::time::Instant::now() + Duration::from_secs(3);
    let scan = super::dirty_digests_until(root.to_string_lossy().into_owned(), Some(cutoff));
    let (reached, scan) = crate::hook_edit_owners::pause::while_parked(
        crate::hook_edit_owners::pause::Point::ShellStatusScanned,
        scan,
        async {
            tokio::time::sleep_until(cutoff.into()).await;
            Ok(())
        },
    )
    .await?;
    assert!(reached, "Git status finished before the cutoff");
    let error = scan.expect_err("fingerprinting starts after the cutoff");
    assert!(matches!(
        error.downcast_ref::<gobby_core::postgres_pool::TransactionError>(),
        Some(gobby_core::postgres_pool::TransactionError::DeadlinePassed)
    ));
    let timing = error
        .downcast_ref::<super::ShellScanTiming>()
        .expect("cutoff carries phase timing");
    assert!(timing.git_status_elapsed_ms < 3_000);
    assert!(timing.fingerprint_queue_ms.is_some());
    assert!(timing.fingerprint_run_ms.is_some());
    Ok(())
}

fn names(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn digests(values: &[(&str, Option<&str>)]) -> Digests {
    values
        .iter()
        .map(|(path, digest)| ((*path).into(), digest.map(str::to_owned)))
        .collect()
}

#[test]
fn checkout_and_execution_identity_follow_the_admitted_call() {
    let first = Path::new("/worktree/first");
    let second = Path::new("/worktree/second");
    assert_eq!(select_checkout(&[], None, Some(first)), Some(first));
    assert_eq!(
        select_checkout(&[], Some(second), Some(first)),
        Some(second)
    );
    assert_eq!(
        select_checkout(&[Some(second), Some(second)], Some(first), Some(first)),
        Some(second)
    );
    assert_eq!(
        select_checkout(&[Some(first), Some(second)], None, Some(first)),
        None
    );
    assert_eq!(select_checkout(&[None], None, Some(first)), None);
    assert_eq!(select_checkout(&[], None, None), None);

    let trusted = json!({"verification_execution_id": "outer"});
    let empty = json!({"verification_execution_id": ""});
    let malformed = json!({"verification_execution_id": 19});
    assert_eq!(
        execution_id(trusted.as_object().unwrap(), Some("request")),
        Some("outer")
    );
    assert_eq!(
        execution_id(empty.as_object().unwrap(), Some("request")),
        Some("request")
    );
    assert_eq!(execution_id(malformed.as_object().unwrap(), None), None);
}

#[test]
fn background_receipt_retains_partial_proof_and_prefers_structured_identity() {
    let cases = [
        (json!({"tool_output": {"stdout": "done"}}), None),
        (
            json!({"tool_result": "Command running in background with ID: task_1. Output is being written to: /tmp/receipt.log."}),
            Some((Some("task_1"), Some("/tmp/receipt.log"))),
        ),
        (
            json!({"tool_output": {"stdout": "ordinary output", "backgroundTaskId": "structured", "stderr": "Output is being written to: /tmp/structured.log."}}),
            Some((Some("structured"), Some("/tmp/structured.log"))),
        ),
        (
            json!({"tool_response": {"stdout": "prefix\nCommand running in background with ID: pending"}}),
            Some((Some("pending"), None)),
        ),
        (
            json!({"tool_response": "Command did not complete within its 45s timeout and was moved to the background (ID: timeout). Output is being written to: /tmp/output.with.dots."}),
            Some((Some("timeout"), Some("/tmp/output.with.dots"))),
        ),
        (
            json!({"tool_output": "Command running in background with ID: "}),
            Some((None, None)),
        ),
        (
            json!({"tool_output": {"backgroundTaskId": 7, "stderr": "Command running in background with ID: stderr_only"}}),
            None,
        ),
        (
            json!({"tool_output": {}, "tool_result": "Command running in background with ID: ignored"}),
            None,
        ),
    ];
    for (data, want) in cases {
        let want = want.map(|(job, path)| BackgroundReceipt {
            job_id: job.map(str::to_owned),
            output_path: path.map(str::to_owned),
        });
        assert_eq!(background_receipt(&data), want, "{data}");
    }
}

#[test]
fn before_tool_selects_snapshot_or_registration_and_preserves_binding() {
    let claimed = Binding {
        started_at: 42.0,
        attributable: true,
    };
    let unclaimed = Binding {
        started_at: 43.0,
        attributable: false,
    };
    assert_eq!(
        store::begin(false, false, Some(claimed), true),
        Begin::Ignore
    );
    assert_eq!(store::begin(true, true, Some(claimed), true), Begin::Ignore);
    assert_eq!(
        store::begin(true, false, None, false),
        Begin::SnapshotClaimed
    );
    assert_eq!(
        store::begin(true, false, Some(claimed), false),
        Begin::Ignore
    );
    assert_eq!(
        store::begin(true, false, Some(claimed), true),
        Begin::Register(claimed)
    );
    assert_eq!(
        store::begin(true, false, Some(unclaimed), true),
        Begin::Register(unclaimed)
    );
}

#[test]
fn after_tool_keeps_background_and_unverified_calls_in_flight() {
    let full = BackgroundReceipt {
        job_id: Some("background".into()),
        output_path: Some("/tmp/receipt.log".into()),
    };
    let partial = BackgroundReceipt {
        job_id: None,
        output_path: None,
    };
    assert_eq!(store::record(false, true, Some(&full)), Record::Ignore);
    assert_eq!(store::record(true, false, None), Record::Settle);
    assert_eq!(store::record(true, true, None), Record::Defer);
    assert_eq!(store::record(true, false, Some(&full)), Record::Defer);
    assert_eq!(store::record(true, false, Some(&partial)), Record::Defer);

    assert!(store::is_fresh(10.0, 609.0, false, false));
    assert!(!store::is_fresh(10.0, 610.0, false, false));
    assert!(store::is_fresh(10.0, 10_000.0, true, false));
    assert!(store::is_fresh(10.0, 10_000.0, false, true));
}

#[test]
fn settling_preserves_only_dirty_overlap_and_excludes_foreign_paths() {
    let before = digests(&[
        ("same", Some("2")),
        ("changed", Some("old")),
        ("cleaned", Some("dirty")),
        ("still-dirty", Some("held")),
        ("deleted", Some("old")),
    ]);
    let after = digests(&[
        ("same", Some("2")),
        ("changed", Some("new")),
        ("added", Some("new")),
        ("still-dirty", Some("held")),
        ("deleted", None),
    ]);
    let overlaps = names(&["cleaned", "still-dirty"]);
    let foreign = names(&["added"]);
    let clean = store::settle(&before, Some(&after), &overlaps, false, true, &foreign);
    assert_eq!(
        clean.changed,
        names(&["changed", "added", "cleaned", "deleted"])
    );
    assert_eq!(clean.overlaps, names(&["still-dirty"]));
    assert_eq!(
        clean.attributable_paths,
        names(&["changed", "cleaned", "deleted"])
    );

    let shared = store::settle(&before, Some(&after), &overlaps, true, true, &foreign);
    assert_eq!(
        shared.overlaps,
        names(&["changed", "added", "deleted", "still-dirty"])
    );
    assert!(shared.attributable_paths.is_empty());
    assert!(
        store::settle(&before, Some(&after), &overlaps, false, false, &foreign)
            .attributable_paths
            .is_empty()
    );
    let unknown = store::settle(&before, None, &overlaps, true, true, &foreign);
    assert!(unknown.changed.is_empty());
    assert_eq!(unknown.overlaps, overlaps);
    assert!(unknown.attributable_paths.is_empty());
}

#[test]
fn adoption_only_credits_changed_claimed_paths_and_keeps_unreadable_evidence() {
    let mut owned = [
        "changed",
        "removed",
        "same",
        "overlap",
        "unreadable",
        "released",
    ]
    .into_iter()
    .map(|path| {
        (
            path.to_owned(),
            OwnedPath {
                task_id: if path == "released" { "other" } else { "task" }.into(),
                digest: Some("before".into()),
            },
        )
    })
    .collect();
    let observed = digests(&[
        ("changed", Some("after")),
        ("removed", None),
        ("same", Some("before")),
        ("overlap", Some("after")),
        ("released", Some("after")),
        ("unowned", Some("after")),
    ]);
    let adopted = store::adopt(
        &mut owned,
        &observed,
        &names(&["overlap"]),
        &names(&["task"]),
    );
    assert_eq!(
        adopted,
        BTreeMap::from([(
            "task".into(),
            digests(&[("changed", Some("after")), ("removed", None)])
        )])
    );
    assert_eq!(owned["unreadable"].digest.as_deref(), Some("before"));
    assert_eq!(owned["overlap"].digest.as_deref(), Some("after"));
    assert!(!owned.contains_key("unowned"));
}

const OWNER: Uuid = Uuid::from_u128(201);
const PEER: Uuid = Uuid::from_u128(202);
const REMOTE_OWNER: Uuid = Uuid::from_u128(203);
const MACHINE: Uuid = Uuid::from_u128(301);
const REMOTE: Uuid = Uuid::from_u128(302);
const PROJECT: Uuid = Uuid::from_u128(401);

async fn ledger_fixture() -> anyhow::Result<(RunDatabase, Pool)> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-shell-receipts-test".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )?;
    pool.get().await?.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
             ('00000000-0000-0000-0000-000000000001', 'shell-receipt@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
             ('{MACHINE}', 'shell-local', '00000000-0000-0000-0000-000000000001'),
             ('{REMOTE}', 'shell-remote', '00000000-0000-0000-0000-000000000001');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'shell-fixture');
         INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ('{MACHINE}', '{PROJECT}', '/fixture/worktree');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
             ('{OWNER}', 'shell-caller', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
             ('{PEER}', 'shell-peer', '{MACHINE}', 'claude', '{PROJECT}', 2, 'active'),
             ('{REMOTE_OWNER}', 'shell-remote', '{REMOTE}', 'claude', '{PROJECT}', 3, 'active');"
    )).await?;
    Ok((database, pool))
}

async fn variables(pool: &Pool, session: Uuid) -> anyhow::Result<serde_json::Value> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?;
    Ok(row.map_or_else(|| json!({}), |row| row.get(0)))
}

#[derive(Default)]
struct TaskReadProbe(Mutex<Option<(i64, i64)>>);

impl ShellWriteLedger for TaskReadProbe {
    async fn claimed_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        locked_claims: Option<&BTreeSet<String>>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        async fn task_scans(txn: &Transaction<'_>) -> anyhow::Result<i64> {
            Ok(txn
                .query_one(
                    "SELECT seq_scan + COALESCE(idx_scan, 0) FROM pg_stat_xact_user_tables
                     WHERE relid = 'public.tasks'::regclass",
                    &[],
                )
                .await?
                .try_get(0)?)
        }

        let before = task_scans(txn).await?;
        let paths = LaneShellLedger
            .claimed_paths(txn, checkout, locked_claims)
            .await?;
        let after = task_scans(txn).await?;
        *self.0.lock().expect("task read probe") = Some((before, after));
        Ok(paths)
    }

    async fn held_paths(
        &self,
        txn: &Transaction<'_>,
        checkout: ShellCheckout<'_>,
        paths: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        LaneShellLedger.held_paths(txn, checkout, paths).await
    }

    async fn record(&self, txn: &Transaction<'_>, edits: ShellEdits<'_>) -> anyhow::Result<()> {
        LaneShellLedger.record(txn, edits).await
    }
}

#[tokio::test]
async fn registered_snapshot_reads_claims_once_and_keeps_only_owned_paths() -> anyhow::Result<()> {
    let (_database, pool) = ledger_fixture().await?;
    let dir = tempfile::tempdir()?;
    let checkout = dir.path().canonicalize()?;
    let root = checkout.to_str().expect("fixture path is UTF-8");
    let own_task = Uuid::from_u128(401);
    let peer_task = Uuid::from_u128(402);
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE project_checkouts SET root_path = $3 WHERE machine_id = $1 AND project_id = $2",
            &[&MACHINE, &PROJECT, &root],
        )
        .await?;
    client
        .execute(
            "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id) VALUES
             ($1, $2, 1, 'Snapshot owner', $3), ($4, $2, 2, 'Snapshot peer', $5)",
            &[&own_task, &PROJECT, &OWNER, &peer_task, &PEER],
        )
        .await?;
    for (session, task, path) in [(OWNER, own_task, "own.rs"), (PEER, peer_task, "peer.rs")] {
        std::fs::write(checkout.join(path), path)?;
        let digest = store::checkout_fingerprint(&checkout, path)
            .flatten()
            .expect("the fixture file exists and can be hashed");
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&session, &json!({
                    "task_edited_checkout_hashes": {(task.to_string()): {(root): {(path): digest}}},
                })],
            )
            .await?;
    }
    drop(client);

    let store = Store {
        pool: &pool,
        session: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
    };
    let ledger = TaskReadProbe::default();
    store.snapshot(&ledger, root, "claim-probe").await?;

    let stored = variables(&pool, OWNER).await?;
    let owned = stored["claimed_shell_snapshots"]["claim-probe"]["owned"]
        .as_object()
        .expect("the registered snapshot is populated");
    assert_eq!(
        owned.keys().map(String::as_str).collect::<Vec<_>>(),
        ["own.rs"]
    );
    assert_eq!(owned["own.rs"]["task_id"], own_task.to_string());
    let (before, after) = ledger
        .0
        .lock()
        .expect("task read probe")
        .expect("ledger was called");
    assert!(
        before > 0,
        "the snapshot must first read the scoped task claims"
    );
    assert_eq!(after, before, "the ledger read the tasks table again");
    Ok(())
}

#[tokio::test]
async fn registered_receipts_persist_and_overlap_only_on_the_bound_machine() -> anyhow::Result<()> {
    let (_database, pool) = ledger_fixture().await?;
    let scope = HookMutationScope {
        machine_id: MACHINE,
        project_id: PROJECT,
    };
    let caller = Store {
        pool: &pool,
        session: OWNER,
        scope,
    };
    let wrong_scope = Store {
        pool: &pool,
        session: REMOTE_OWNER,
        scope,
    };
    let before = digests(&[("a.txt", Some("digest"))]);
    let binding = Binding {
        started_at: 30.0,
        attributable: true,
    };
    let root = "/fixture/worktree";
    let peer_calls = json!({"worktree_shell_calls": {
        "live": {"started_at": 88.0, "root": root, "overlapped": false},
        "stale": {"started_at": 1.0, "root": root, "overlapped": false},
        "pending": {"started_at": 1.0, "root": root, "overlapped": false, "pending_receipt": true},
        "elsewhere": {"started_at": 88.0, "root": "/fixture/other", "overlapped": false}
    }});
    for session in [PEER, REMOTE_OWNER] {
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&session, &peer_calls],
            )
            .await?;
    }
    let _ = wrong_scope
        .register(root, "foreign", &before, binding, 700.0, None)
        .await;
    caller
        .register(root, "caller", &before, binding, 650.0, None)
        .await?;
    let caller_vars = variables(&pool, OWNER).await?;
    // Each registration carries its own token: the one a settlement reads back. The rest of the
    // receipt is exact.
    let admitted = Store::current_registration(&caller.read().await?, "caller")
        .ok_or_else(|| anyhow::anyhow!("a settlement reads no registration token"))?;
    anyhow::ensure!(
        Uuid::parse_str(&admitted).is_ok(),
        "the registration token is no UUID: {admitted}"
    );
    let mut receipt = caller_vars["worktree_shell_calls"]["caller"].clone();
    let registration = receipt
        .as_object_mut()
        .and_then(|receipt| receipt.remove("registration"));
    assert_eq!(registration, Some(json!(admitted)));
    assert_eq!(
        receipt,
        json!({"root": root, "started_at": 650.0, "attributable": true, "overlapped": true,
            "dirty": {"a.txt": "digest"}, "task_started_at": 30.0}),
        "the admitted worktree receipt must exist and hold the recorded overlap"
    );
    let peer = variables(&pool, PEER).await?;
    for id in ["live", "pending"] {
        assert_eq!(peer["worktree_shell_calls"][id]["overlapped"], true, "{id}");
    }
    for id in ["stale", "elsewhere"] {
        assert_eq!(
            peer["worktree_shell_calls"][id]["overlapped"], false,
            "{id}"
        );
    }
    assert_eq!(variables(&pool, REMOTE_OWNER).await?, peer_calls);

    caller.defer("missing", None, None).await?;
    assert_eq!(variables(&pool, OWNER).await?, caller_vars);
    caller.defer("caller", None, None).await?;
    assert_eq!(
        variables(&pool, OWNER).await?["worktree_shell_calls"]["caller"]["pending_receipt"],
        true
    );
    let receipt = BackgroundReceipt {
        job_id: Some("job".into()),
        output_path: Some("/fixture/receipt.log".into()),
    };
    let tree = JobTree {
        groups: BTreeMap::from([(21, 1021.0)]),
        sessions: BTreeMap::new(),
    };
    caller.defer("caller", Some(&receipt), Some(&tree)).await?;
    let stored = &variables(&pool, OWNER).await?["worktree_shell_calls"]["caller"];
    assert_eq!(stored["output_path"], "/fixture/receipt.log");
    assert_eq!(stored["job_id"], "job");
    assert_eq!(
        stored["job_tree"],
        json!({"groups": {"21": 1021.0}, "sessions": {}})
    );
    assert_eq!(stored["pending_receipt"], false);
    Ok(())
}

/// RED: a new command drops the entry of a long call that still waits for its file credit, and
/// takes a completed call for one in flight.
#[tokio::test]
async fn a_new_command_keeps_an_uncredited_call_and_meets_no_completed_one() -> anyhow::Result<()> {
    let (_database, pool) = ledger_fixture().await?;
    let store = Store {
        pool: &pool,
        session: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
    };
    let root = "/fixture/worktree";
    let uncredited = json!({"started_at": 1.0, "completed_at": 690.0, "root": root,
        "overlapped": false});
    let completed = json!({"started_at": 680.0, "completed_at": 690.0, "root": root,
        "overlapped": false});
    for (session, call) in [(OWNER, &uncredited), (PEER, &completed)] {
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&session, &json!({"worktree_shell_calls": {"done": call}})],
            )
            .await?;
    }
    let binding = Binding {
        started_at: 30.0,
        attributable: true,
    };
    store
        .register(root, "next", &digests(&[]), binding, 700.0, None)
        .await?;

    let own = variables(&pool, OWNER).await?;
    assert_eq!(own["worktree_shell_calls"]["done"], uncredited, "{own}");
    assert_eq!(own["worktree_shell_calls"]["next"]["overlapped"], false);
    let peer = variables(&pool, PEER).await?;
    assert_eq!(peer["worktree_shell_calls"]["done"], completed, "{peer}");
    Ok(())
}

/// A stopped job's call already lost the credit of a file, and its checkout is no longer
/// registered. The settlement answers the checkout once, which its caller logs, and credits
/// nothing.
#[tokio::test]
async fn a_stopped_call_answers_its_lost_credit_without_its_checkout() -> anyhow::Result<()> {
    let (_database, pool) = ledger_fixture().await?;
    let store = Store {
        pool: &pool,
        session: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
    };
    let root = "/fixture/unregistered";
    let snapshot = json!({"checkout_root": root, "output_path": "/fixture/output",
        "owned": {"owned.rs": {"task_id": "task", "digest": "before"}}, "credit_lost": true});
    pool.get()
        .await?
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[
                &OWNER,
                &json!({"claimed_shell_snapshots": {"stopped": snapshot}}),
            ],
        )
        .await?;

    let settle =
        || store.adopt_snapshot("stopped", None, None, store::Completion::JobsStopped, None);
    assert_eq!(settle().await?.as_deref(), Some(root));
    assert_eq!(settle().await?, None);
    let after = variables(&pool, OWNER).await?;
    assert!(after["claimed_shell_snapshots"].is_null(), "{after}");
    assert!(after["task_edited_checkout_hashes"].is_null(), "{after}");
    Ok(())
}

#[tokio::test]
async fn peer_that_moves_while_registration_waits_stays_out_of_scope() -> anyhow::Result<()> {
    let (_database, pool) = ledger_fixture().await?;
    let other_project = Uuid::from_u128(97);
    let root = "/fixture/worktree";
    let peer_calls = json!({"worktree_shell_calls": {
        "live": {"started_at": 60.0, "root": root, "overlapped": false}
    }});
    let mover = pool.get().await?;
    mover
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'shell-peer-moved')",
            &[&other_project],
        )
        .await?;
    mover
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&PEER, &peer_calls],
        )
        .await?;
    drop(mover);
    let (started, ready) = tokio::sync::oneshot::channel();
    let lock = SessionVariableMutation { session_id: PEER };
    let move_peer = pool.transaction(Some(&lock), async move |movement| {
        started
            .send(())
            .map_err(|_| anyhow::anyhow!("registration ended early"))?;
        wait_for_advisory_waiter(movement).await?;
        movement
            .execute(
                "UPDATE sessions SET project_id = $1 WHERE id = $2",
                &[&other_project, &PEER],
            )
            .await?;
        Ok::<_, anyhow::Error>(())
    });
    let caller = Store {
        pool: &pool,
        session: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
    };
    let before = Digests::new();
    let binding = Binding {
        started_at: 60.0,
        attributable: true,
    };
    let register = async {
        ready.await?;
        caller
            .register(root, "caller", &before, binding, 61.0, None)
            .await
    };
    tokio::try_join!(register, move_peer)?;

    assert_eq!(variables(&pool, PEER).await?, peer_calls);
    assert_eq!(
        variables(&pool, OWNER).await?["worktree_shell_calls"]["caller"]["overlapped"],
        false
    );
    Ok(())
}

async fn wait_for_advisory_waiter(txn: &Transaction<'_>) -> anyhow::Result<()> {
    let blocker: i32 = txn.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = txn
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                     WHERE NOT granted AND locktype = 'advisory'
                       AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&blocker],
                )
                .await?
                .get(0);
            if waiting {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn session_status_and_receipt_share_the_variable_then_row_lock_order() -> anyhow::Result<()> {
    let (_database, pool) = ledger_fixture().await?;
    let store = Store {
        pool: &pool,
        session: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
    };
    store
        .register(
            "/fixture/worktree",
            "caller",
            &Digests::new(),
            Binding {
                started_at: 60.0,
                attributable: true,
            },
            61.0,
            None,
        )
        .await?;
    let (started, ready) = tokio::sync::oneshot::channel();
    let lock = SessionVariableMutation { session_id: OWNER };
    let change_status = pool.transaction(Some(&lock), async move |txn| {
        started
            .send(())
            .map_err(|_| anyhow::anyhow!("receipt ended early"))?;
        wait_for_advisory_waiter(txn).await?;
        let updated = update_status_in(txn, OWNER, "paused", None, Arc::new(|_| {})).await?;
        assert_eq!(
            updated.and_then(|row| row.status).as_deref(),
            Some("paused")
        );
        Ok::<_, anyhow::Error>(())
    });
    let defer = async {
        ready.await?;
        store.defer("caller", None, None).await
    };
    tokio::try_join!(defer, change_status)?;
    assert_eq!(
        variables(&pool, OWNER).await?["worktree_shell_calls"]["caller"]["pending_receipt"],
        true
    );
    Ok(())
}

#[tokio::test]
async fn checkout_removed_after_admission_cannot_receive_a_receipt() -> anyhow::Result<()> {
    let (_database, pool) = ledger_fixture().await?;
    let caller = Store {
        pool: &pool,
        session: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
    };
    let root = "/fixture/worktree";
    assert!(caller.registered(root).await?);
    let before = Digests::new();
    let binding = Binding {
        started_at: 60.0,
        attributable: true,
    };
    caller
        .register(root, "prior", &before, binding, 61.0, None)
        .await?;
    let initial = variables(&pool, OWNER).await?;
    let (started, ready) = tokio::sync::oneshot::channel();
    let lock = SessionVariableMutation { session_id: OWNER };
    let remove_checkout = pool.transaction(Some(&lock), async move |txn| {
        started
            .send(())
            .map_err(|_| anyhow::anyhow!("registration ended early"))?;
        wait_for_advisory_waiter(txn).await?;
        txn.execute(
            "DELETE FROM project_checkouts WHERE machine_id = $1 AND project_id = $2
             AND root_path = $3",
            &[&MACHINE, &PROJECT, &root],
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    });
    let register = async {
        ready.await?;
        caller
            .register(root, "stale", &before, binding, 62.0, None)
            .await
    };
    tokio::try_join!(register, remove_checkout)?;

    caller.defer("prior", None, None).await?;
    assert_eq!(variables(&pool, OWNER).await?, initial);
    Ok(())
}

#[tokio::test]
async fn only_an_active_clone_of_this_project_and_machine_receives_a_receipt() -> anyhow::Result<()>
{
    let (_database, pool) = ledger_fixture().await?;
    let other_project = Uuid::from_u128(402);
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'shell-other')",
            &[&other_project],
        )
        .await?;
    for (root, machine, project, status) in [
        ("/fixture/active", MACHINE, PROJECT, "active"),
        ("/fixture/syncing", MACHINE, PROJECT, "syncing"),
        ("/fixture/project", MACHINE, other_project, "active"),
        ("/fixture/machine", REMOTE, PROJECT, "active"),
    ] {
        client
            .execute(
                "INSERT INTO clones (id, project_id, machine_id, clone_path, status)
                 VALUES ($1, $2, $3, $4, $5)",
                &[&Uuid::new_v4(), &project, &machine, &root, &status],
            )
            .await?;
    }
    drop(client);
    let caller = Store {
        pool: &pool,
        session: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
    };
    let binding = Binding {
        started_at: 60.0,
        attributable: true,
    };
    let mut registered = Vec::new();
    for root in [
        "/fixture/active",
        "/fixture/syncing",
        "/fixture/project",
        "/fixture/machine",
    ] {
        if caller.registered(root).await? {
            registered.push(root);
        }
        // The write checks the registration again, so it decides on its own.
        caller
            .register(root, root, &Digests::new(), binding, 61.0, None)
            .await?;
    }
    assert_eq!(registered, ["/fixture/active"]);
    let stored = variables(&pool, OWNER).await?;
    let receipts: Vec<_> = stored["worktree_shell_calls"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("no receipt was stored"))?
        .keys()
        .collect();
    assert_eq!(receipts, ["/fixture/active"]);
    Ok(())
}

fn process(pid: u32, group: u32, session: u32) -> JobProcess {
    JobProcess {
        pid,
        birth: f64::from(pid) + 1_000.0,
        group,
        session,
    }
}

#[derive(Default)]
struct FakeJobs {
    rows: BTreeMap<u32, JobProcess>,
    descendants: Option<Vec<JobProcess>>,
    holders: BTreeSet<u32>,
    unreadable: BTreeSet<u32>,
    denied_signals: BTreeSet<u32>,
    survive_term: BTreeSet<u32>,
    survive_kill: BTreeSet<u32>,
    unknown_members: bool,
    signals: Mutex<Vec<(u32, bool)>>,
}

impl FakeJobs {
    fn alive(&self, pid: u32) -> bool {
        match self
            .signals
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(target, _)| *target == pid)
        {
            Some((_, true)) => self.survive_kill.contains(&pid),
            Some((_, false)) => self.survive_term.contains(&pid),
            None => true,
        }
    }
}

impl JobProcesses for FakeJobs {
    fn process(&self, pid: u32) -> io::Result<Option<JobProcess>> {
        if self.unreadable.contains(&pid) {
            return Err(io::Error::other("fixture process unreadable"));
        }
        Ok(self.rows.get(&pid).copied().filter(|p| self.alive(p.pid)))
    }

    fn descendants(&self, _pid: u32) -> Option<Vec<JobProcess>> {
        self.descendants.clone()
    }

    fn holds_output(&self, process: JobProcess, output: &Path) -> Option<bool> {
        (!self.unreadable.contains(&process.pid))
            .then(|| output == Path::new("/tmp/receipt.log") && self.holders.contains(&process.pid))
    }

    fn members(&self, tree: &JobTree) -> Option<Vec<JobProcess>> {
        (!self.unknown_members).then(|| {
            self.rows
                .values()
                .copied()
                .filter(|p| {
                    self.alive(p.pid)
                        && (tree.groups.contains_key(&p.group)
                            || tree.sessions.contains_key(&p.session))
                })
                .collect()
        })
    }

    fn signal(&self, process: JobProcess, force: bool) -> bool {
        if self.denied_signals.contains(&process.pid) {
            return false;
        }
        self.signals.lock().unwrap().push((process.pid, force));
        true
    }

    fn wait_for_exit(
        &self,
        processes: &[JobProcess],
        _timeout: Duration,
    ) -> Option<Vec<JobProcess>> {
        Some(
            processes
                .iter()
                .copied()
                .filter(|p| self.alive(p.pid))
                .collect(),
        )
    }
}

#[test]
fn capture_records_only_verified_descendant_job_leaders_holding_the_receipt() {
    let owner = process(11, 11, 11);
    let leader = process(21, 21, 21);
    let child = process(22, 21, 21);
    let host = process(40, 40, 40);
    let mut jobs = FakeJobs {
        rows: BTreeMap::from([
            (owner.pid, owner),
            (leader.pid, leader),
            (child.pid, child),
            (host.pid, host),
        ]),
        descendants: Some(vec![leader, child, host]),
        holders: BTreeSet::from([child.pid, host.pid]),
        ..FakeJobs::default()
    };
    let trusted = Some((owner.pid, owner.birth));
    let output = Some(Path::new("/tmp/receipt.log"));
    assert_eq!(
        job_tree::capture(&jobs, trusted, host.pid, output),
        Some(JobTree {
            groups: BTreeMap::from([(leader.pid, leader.birth)]),
            sessions: BTreeMap::from([(leader.pid, leader.birth)]),
        })
    );
    assert!(job_tree::capture(&jobs, None, host.pid, output).is_none());
    assert!(
        job_tree::capture(
            &jobs,
            Some((owner.pid, owner.birth - 1.0)),
            host.pid,
            output
        )
        .is_none()
    );
    assert!(job_tree::capture(&jobs, trusted, host.pid, None).is_none());
    assert!(job_tree::capture(&jobs, trusted, host.pid, Some(Path::new("/tmp/other"))).is_none());
    jobs.unreadable.insert(child.pid);
    assert!(job_tree::capture(&jobs, trusted, host.pid, output).is_none());
    jobs.unreadable.clear();
    jobs.descendants = Some(vec![child]);
    assert!(job_tree::capture(&jobs, trusted, host.pid, output).is_none());
    jobs.descendants = Some(vec![JobProcess {
        group: owner.group,
        ..child
    }]);
    assert!(job_tree::capture(&jobs, trusted, host.pid, output).is_none());
    jobs.descendants = None;
    assert!(job_tree::capture(&jobs, trusted, host.pid, output).is_none());
}

#[test]
fn graceful_stop_reports_only_verified_empty_calls_and_never_signals_host_or_owner() {
    let owner = process(11, 21, 21);
    let leader = process(21, 21, 21);
    let member = process(22, 21, 21);
    let host = process(40, 21, 21);
    let jobs = FakeJobs {
        rows: [owner, leader, member, host]
            .into_iter()
            .map(|p| (p.pid, p))
            .collect(),
        survive_term: BTreeSet::from([member.pid]),
        ..FakeJobs::default()
    };
    let tree = JobTree {
        groups: BTreeMap::from([(leader.pid, leader.birth)]),
        sessions: BTreeMap::from([(leader.pid, leader.birth)]),
    };
    let recycled = JobTree {
        groups: BTreeMap::from([(leader.pid, leader.birth - 1.0)]),
        sessions: BTreeMap::new(),
    };
    let job = json!({"output_path": "/fixture/output", "job_tree": tree});
    let calls = store::waiting_trees(&json!({
        "worktree_shell_calls": {
            "ended": job,
            "conflict": job,
            "no-proof": {"output_path": "/fixture/output"}
        },
        "claimed_shell_snapshots": {
            "ended": job,
            "recycled": {"output_path": "/fixture/output", "job_tree": recycled},
            "conflict": {"output_path": "/fixture/other-output", "job_tree": tree}
        },
        "git_operation_ownership": {
            "operation": {"call_id": "same-job", "pending": true,
                "output_path": "/fixture/output", "job_tree": tree},
            "inactive": {"call_id": "inactive", "pending": false,
                "output_path": "/fixture/output", "job_tree": tree}
        }
    }));
    assert_eq!(
        calls.keys().cloned().collect::<BTreeSet<_>>(),
        names(&["ended", "recycled", "same-job"])
    );
    assert_eq!(
        job_tree::stop(&jobs, Some(owner.pid), host.pid, &calls),
        names(&["ended", "same-job"])
    );
    assert_eq!(
        *jobs.signals.lock().unwrap(),
        [(leader.pid, false), (member.pid, false), (member.pid, true)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_stop_uses_proof_replaced_while_waiting_for_authorization() -> anyhow::Result<()> {
    let (_database, pool) = ledger_fixture().await?;
    let owner = process(11, 11, 11);
    let leader = process(21, 21, 21);
    let host = process(40, 40, 40);
    let jobs = FakeJobs {
        rows: [owner, leader, host]
            .into_iter()
            .map(|p| (p.pid, p))
            .collect(),
        ..FakeJobs::default()
    };
    let terminal = json!({
        "parent_pid": owner.pid, "parent_create_time": owner.birth, "parent_name": "fixture"
    });
    let proof = |birth| {
        json!({"worktree_shell_calls": {
            "waiting": {"output_path": "/fixture/output", "job_tree": {
                "groups": { leader.pid.to_string(): birth }, "sessions": {}
            }}
        }})
    };
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
            &[&OWNER, &terminal],
        )
        .await?;
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&OWNER, &proof(leader.birth)],
        )
        .await?;
    drop(client);

    let caller = Store {
        pool: &pool,
        session: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
    };
    let (started, ready) = tokio::sync::oneshot::channel();
    let lock = SessionVariableMutation { session_id: OWNER };
    let replace_proof = pool.transaction(Some(&lock), async move |txn| {
        started
            .send(())
            .map_err(|_| anyhow::anyhow!("teardown ended early"))?;
        wait_for_advisory_waiter(txn).await?;
        txn.execute(
            "UPDATE session_variables SET variables = $2 WHERE session_id = $1",
            &[&OWNER, &proof(leader.birth - 1.0)],
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    });
    let graceful_stop = async {
        ready.await?;
        caller.stop_waiting(&jobs, host.pid).await
    };
    let (empty, ()) = tokio::try_join!(graceful_stop, replace_proof)?;
    assert!(empty.is_empty());
    assert!(jobs.signals.lock().unwrap().is_empty());
    Ok(())
}

#[cfg(unix)]
#[test]
fn checkout_fingerprints_hash_leaf_links_and_refuse_linked_ancestors() -> anyhow::Result<()> {
    use std::{fs, os::unix::fs::symlink};

    let checkout = tempfile::tempdir()?;
    let foreign = tempfile::tempdir()?;
    let root = checkout.path().canonicalize()?;
    fs::write(foreign.path().join("secret"), b"foreign file")?;
    symlink(foreign.path(), root.join("linked"))?;
    assert_eq!(store::checkout_fingerprint(&root, "linked/secret"), None);
    assert_eq!(
        store::checkout_fingerprint(&root, "linked"),
        Some(Some(gobby_sessions::git_blob_sha1(
            foreign.path().as_os_str().as_encoded_bytes()
        )))
    );
    assert_eq!(
        store::checkout_fingerprint(&root, "missing/file"),
        Some(None)
    );
    Ok(())
}

#[test]
fn graceful_stop_refuses_unknown_and_retains_survivors() {
    let leader = process(21, 21, 21);
    let tree = JobTree {
        groups: BTreeMap::from([(leader.pid, leader.birth)]),
        sessions: BTreeMap::new(),
    };
    let calls = BTreeMap::from([("waiting".into(), tree)]);
    let mut jobs = FakeJobs {
        rows: BTreeMap::from([(leader.pid, leader)]),
        ..FakeJobs::default()
    };
    assert!(job_tree::stop(&jobs, Some(11), 40, &BTreeMap::new()).is_empty());
    jobs.unknown_members = true;
    assert!(job_tree::stop(&jobs, Some(11), 40, &calls).is_empty());
    jobs.unknown_members = false;
    jobs.unreadable.insert(leader.pid);
    assert!(job_tree::stop(&jobs, Some(11), 40, &calls).is_empty());
    jobs.unreadable.clear();
    jobs.denied_signals.insert(leader.pid);
    assert!(job_tree::stop(&jobs, Some(11), 40, &calls).is_empty());
    assert!(jobs.signals.lock().unwrap().is_empty());
    jobs.denied_signals.clear();
    jobs.survive_term.insert(leader.pid);
    jobs.survive_kill.insert(leader.pid);
    assert!(job_tree::stop(&jobs, Some(11), 40, &calls).is_empty());
    assert_eq!(
        *jobs.signals.lock().unwrap(),
        [(leader.pid, false), (leader.pid, true)]
    );
    jobs.rows.clear();
    assert_eq!(
        job_tree::stop(&jobs, Some(11), 40, &calls),
        names(&["waiting"])
    );
}
