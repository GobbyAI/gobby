use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::json;
use uuid::Uuid;

use super::{
    BackgroundReceipt, background_receipt, execution_id,
    job_tree::{self, JobProcess, JobProcesses, JobTree},
    select_checkout,
    store::{self, Begin, Binding, Digests, OwnedPath, Record, Store},
};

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
            output_path: path.map(PathBuf::from),
        });
        assert_eq!(
            background_receipt(data.as_object().unwrap()),
            want,
            "{data}"
        );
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
        .register(root, "foreign", &before, binding, 700.0)
        .await;
    caller
        .register(root, "caller", &before, binding, 650.0)
        .await?;
    let caller_vars = variables(&pool, OWNER).await?;
    assert_eq!(
        caller_vars["worktree_shell_calls"]["caller"],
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
    let calls = BTreeMap::from([
        ("ended".into(), tree.clone()),
        ("same-job".into(), tree),
        ("no-proof".into(), JobTree::default()),
        (
            "recycled".into(),
            JobTree {
                groups: BTreeMap::from([(leader.pid, leader.birth - 1.0)]),
                sessions: BTreeMap::new(),
            },
        ),
    ]);
    assert_eq!(
        job_tree::stop(&jobs, Some(owner.pid), host.pid, &calls),
        names(&["ended", "same-job"])
    );
    assert_eq!(
        *jobs.signals.lock().unwrap(),
        [(leader.pid, false), (member.pid, false), (member.pid, true)]
    );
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
