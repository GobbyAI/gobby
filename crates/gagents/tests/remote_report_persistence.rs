use std::collections::BTreeMap;
use std::time::Duration;

use gobby_agents::remote_report_sandbox::{ReportedSandbox, apply_sandbox_records};
use gobby_agents::remote_report_workspace::{
    ReportedWorkspace, WorkspaceMode, record_remote_workspaces,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

const USER: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000001");
const PROJECT: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000002");
const MACHINE: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000003");
const FOREIGN_MACHINE: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000004");
const PARENT: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000005");
const CHILD: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000006");
const FOREIGN_PARENT: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000007");
const RUN: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000008");
const FOREIGN_RUN: Uuid = uuid!("69fd0010-c884-4150-affe-bf2100000009");
const TERMINAL: Uuid = uuid!("69fd0010-c884-4150-affe-bf210000000a");
const FOREIGN_TERMINAL: Uuid = uuid!("69fd0010-c884-4150-affe-bf210000000b");
const WORKTREE: Uuid = uuid!("69fd0010-c884-4150-affe-bf210000000c");

fn fixture(test: impl AsyncFnOnce(&Pool)) {
    let url = database_url_for_tests().expect("isolated test hub URL");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("protected test hub");
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )
    .expect("migrated report persistence fixture database");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-node-report-persistence-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("report persistence fixture pool");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("report persistence fixture runtime")
        .block_on(async {
            let client = pool.get().await.expect("seed connection");
            client
                .batch_execute(&format!(
                    "INSERT INTO users (id, email, name, password_hash) VALUES
                       ('{USER}', 'node-report@example.test', 'Synthetic', 'synthetic');
                     INSERT INTO machines (id, hostname, owner_user_id) VALUES
                       ('{MACHINE}', 'fixture-report', '{USER}'),
                       ('{FOREIGN_MACHINE}', 'fixture-foreign-report', '{USER}');
                     INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture-node-report');
                     INSERT INTO sessions
                       (id, external_id, machine_id, source, project_id, seq_num, status) VALUES
                       ('{PARENT}', 'report-parent', '{MACHINE}', 'codex', '{PROJECT}', 1, 'active'),
                       ('{CHILD}', 'report-child', '{MACHINE}', 'codex', '{PROJECT}', 2, 'active'),
                       ('{FOREIGN_PARENT}', 'report-foreign', '{FOREIGN_MACHINE}', 'codex', '{PROJECT}', 3, 'active');
                     INSERT INTO agent_runs
                       (id, machine_id, parent_session_id, child_session_id, provider, prompt, status) VALUES
                       ('{RUN}', '{MACHINE}', '{PARENT}', '{CHILD}', 'fixture', 'fixture', 'running'),
                       ('{FOREIGN_RUN}', '{FOREIGN_MACHINE}', '{FOREIGN_PARENT}', NULL, 'fixture', 'fixture', 'running');
                     INSERT INTO terminals
                       (id, backend, ownership, state, spawn_key, machine_id, project_id, agent_run_id) VALUES
                       ('{TERMINAL}', 'native', 'gobby', 'pending', 'spawn-{TERMINAL}', '{MACHINE}', '{PROJECT}', '{RUN}'),
                       ('{FOREIGN_TERMINAL}', 'native', 'gobby', 'pending', 'spawn-{FOREIGN_TERMINAL}', '{FOREIGN_MACHINE}', '{PROJECT}', '{FOREIGN_RUN}');"
                ))
                .await
                .expect("seed report machines, sessions, runs and terminals");
            drop(client);
            test(&pool).await;
        });
    drop(pool);
    database
        .teardown()
        .expect("drop report persistence fixture database");
}

fn workspace<'a>(run: &'a str, terminal: &'a str, path: &'a str) -> ReportedWorkspace<'a> {
    ReportedWorkspace {
        run_id: run,
        terminal_id: terminal,
        launched: true,
        mode: WorkspaceMode::Worktree,
        path,
        branch_name: "report-topic",
        base_branch: Some("main"),
    }
}

fn sandbox<'a>(run: &'a str, denials: &'a BTreeMap<String, u64>) -> ReportedSandbox<'a> {
    ReportedSandbox {
        run_id: run,
        runtime_version: "1.2.3",
        policy_schema_version: 1,
        policy_hash: "fixture-policy-hash",
        violation_count: 3,
        violation_count_truncated: false,
        denial_operations: denials,
        recent_violations: None,
    }
}

async fn metadata(pool: &Pool, run: Uuid) -> Option<Value> {
    pool.get()
        .await
        .unwrap()
        .query_one(
            "SELECT resume_metadata_json FROM agent_runs WHERE id = $1",
            &[&run],
        )
        .await
        .unwrap()
        .get(0)
}

#[test]
fn workspace_writes_require_a_launched_matching_terminal_on_the_reporting_machine() {
    fixture(async |pool| {
        let run = RUN.to_string();
        let terminal = TERMINAL.to_string();
        let foreign_run = FOREIGN_RUN.to_string();
        let foreign_terminal = FOREIGN_TERMINAL.to_string();
        let entries = [
            workspace(&run, &terminal, "/fixture/report"),
            ReportedWorkspace {
                branch_name: "foreign",
                ..workspace(&foreign_run, &foreign_terminal, "/fixture/foreign")
            },
            ReportedWorkspace {
                branch_name: "mismatched",
                ..workspace(&run, &foreign_terminal, "/fixture/mismatched")
            },
            ReportedWorkspace {
                branch_name: "invalid",
                ..workspace("invalid", &terminal, "/fixture/invalid")
            },
            ReportedWorkspace {
                launched: false,
                mode: WorkspaceMode::Clone,
                ..workspace(&run, &terminal, "/fixture/unlaunched")
            },
        ];
        record_remote_workspaces(pool, MACHINE, &entries)
            .await
            .unwrap();

        let client = pool.get().await.unwrap();
        let rows = client.query(
            "SELECT project_id, machine_id, agent_session_id, worktree_path, branch_name, base_branch, status FROM worktrees WHERE project_id = $1",
            &[&PROJECT],
        ).await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.get::<_, Uuid>("machine_id"), MACHINE);
        assert_eq!(row.get::<_, Option<Uuid>>("agent_session_id"), Some(CHILD));
        assert_eq!(row.get::<_, &str>("worktree_path"), "/fixture/report");
        assert_eq!(row.get::<_, &str>("branch_name"), "report-topic");
        assert_eq!(row.get::<_, &str>("base_branch"), "main");
        assert_eq!(row.get::<_, &str>("status"), "active");
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM clones WHERE project_id = $1",
                &[&PROJECT],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 0);
    });
}

#[test]
fn workspace_path_refresh_and_branch_conflict_preserve_the_rest_of_the_report() {
    fixture(async |pool| {
        let client = pool.get().await.unwrap();
        client.execute(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path, status, updated_at) VALUES ($1, $2, $3, 'report-topic', '/fixture/existing', 'merged', '2000-01-01T00:00:00Z')",
            &[&WORKTREE, &PROJECT, &MACHINE],
        ).await.unwrap();
        drop(client);

        let run = RUN.to_string();
        let terminal = TERMINAL.to_string();
        let entries = [
            ReportedWorkspace {
                branch_name: "different",
                ..workspace(&run, &terminal, "/fixture/existing")
            },
            workspace(&run, &terminal, "/fixture/conflicting-branch"),
            ReportedWorkspace {
                mode: WorkspaceMode::Clone,
                base_branch: None,
                ..workspace(&run, &terminal, "/fixture/clone")
            },
        ];
        record_remote_workspaces(pool, MACHINE, &entries)
            .await
            .unwrap();

        let client = pool.get().await.unwrap();
        let clones = client
            .query(
                "SELECT clone_path, base_branch FROM clones WHERE project_id = $1",
                &[&PROJECT],
            )
            .await
            .unwrap();
        assert_eq!(clones.len(), 1);
        assert_eq!(clones[0].get::<_, &str>(0), "/fixture/clone");
        assert_eq!(clones[0].get::<_, Option<&str>>(1), None);
        let rows = client.query(
            "SELECT id, branch_name, status, updated_at > '2000-01-01T00:00:00Z' FROM worktrees WHERE project_id = $1",
            &[&PROJECT],
        ).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<_, Uuid>(0), WORKTREE);
        assert_eq!(rows[0].get::<_, &str>(1), "report-topic");
        assert_eq!(rows[0].get::<_, &str>(2), "merged");
        assert!(rows[0].get::<_, bool>(3));
    });
}

#[test]
fn first_final_report_wins_even_when_older_and_preserves_unrelated_metadata() {
    fixture(async |pool| {
        let client = pool.get().await.unwrap();
        let initial = json!({"unrelated":true,"sandbox":{"kept":"value"}});
        client
            .execute(
                "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                &[&RUN, &initial],
            )
            .await
            .unwrap();
        drop(client);
        let run = RUN.to_string();
        let denials = BTreeMap::from([("file-write".into(), 3)]);
        apply_sandbox_records(pool, MACHINE, 7, &[sandbox(&run, &denials)])
            .await
            .unwrap();
        let snapshot = metadata(pool, RUN).await.unwrap();
        assert_eq!(snapshot["sandbox"]["report_revision"], 7);
        assert_eq!(
            snapshot["sandbox"]["denial_operations"],
            json!({"file-write":3})
        );

        apply_sandbox_records(
            pool,
            MACHINE,
            6,
            &[ReportedSandbox {
                violation_count: 8,
                ..sandbox(&run, &denials)
            }],
        )
        .await
        .unwrap();
        assert_eq!(metadata(pool, RUN).await.unwrap(), snapshot);
        let events = [json!({"operation":"file-write"})];
        apply_sandbox_records(
            pool,
            MACHINE,
            5,
            &[ReportedSandbox {
                recent_violations: Some(&events),
                violation_count_truncated: true,
                ..sandbox(&run, &denials)
            }],
        )
        .await
        .unwrap();
        let final_snapshot = metadata(pool, RUN).await.unwrap();
        assert_eq!(final_snapshot["sandbox"]["report_revision"], 5);
        assert_eq!(final_snapshot["sandbox"]["report_final"], true);
        assert_eq!(final_snapshot["sandbox"]["violation_count_truncated"], true);
        assert_eq!(
            final_snapshot["sandbox"]["recent_violations"],
            json!(events)
        );
        assert_eq!(final_snapshot["sandbox"]["kept"], "value");
        assert_eq!(final_snapshot["unrelated"], true);
        apply_sandbox_records(
            pool,
            MACHINE,
            9,
            &[
                ReportedSandbox {
                    recent_violations: Some(&[]),
                    violation_count: 2,
                    ..sandbox(&run, &denials)
                },
                sandbox(&run, &denials),
            ],
        )
        .await
        .unwrap();
        assert_eq!(metadata(pool, RUN).await.unwrap(), final_snapshot);
    });
}

#[test]
fn unchanged_live_sandbox_reports_and_foreign_runs_are_ignored() {
    fixture(async |pool| {
        let run = RUN.to_string();
        let foreign = FOREIGN_RUN.to_string();
        let denials = BTreeMap::new();
        apply_sandbox_records(
            pool,
            MACHINE,
            4,
            &[
                sandbox(&run, &denials),
                sandbox(&foreign, &denials),
                sandbox("invalid", &denials),
            ],
        )
        .await
        .unwrap();
        let snapshot = metadata(pool, RUN).await.expect("owned run was updated");
        assert_eq!(snapshot["sandbox"]["report_revision"], 4);
        assert_eq!(snapshot["sandbox"]["enforced"], true);
        assert!(snapshot["sandbox"].get("recent_violations").is_none());
        assert_eq!(metadata(pool, FOREIGN_RUN).await, None);
        apply_sandbox_records(pool, MACHINE, 6, &[sandbox(&run, &denials)])
            .await
            .unwrap();
        assert_eq!(metadata(pool, RUN).await.unwrap(), snapshot);
    });
}
