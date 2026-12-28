//! Public Tasks writes through ordinary daemon startup and the real evaluator binding.

use serde_json::{Value, json};

use super::{MACHINE_ID, PROJECT_ID, admission_open, agent, start_daemon, test_hub, wait_for};

const PARENT: &str = "91800000-0000-4000-8000-000000000001";
const CHILD: &str = "91800000-0000-4000-8000-000000000002";
const HOLDER: &str = "91800000-0000-4000-8000-000000000003";

#[test]
fn task_delete_uses_native_write_and_closes_vacated_parent() {
    let url = test_hub().expect("isolated test hub");
    let daemon = start_daemon().expect("the full daemon starts");
    assert!(wait_for(|| admission_open(&daemon)), "admission opens");
    let mut config: postgres::Config = url.parse().expect("the isolated hub DSN parses");
    config.dbname(
        daemon
            .database_name()
            .expect("the daemon has a test database"),
    );
    let mut db = config
        .connect(postgres::NoTls)
        .expect("connect to the daemon's isolated database");
    db.batch_execute(&format!(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num)
         VALUES ('{HOLDER}', '{HOLDER}', '{MACHINE_ID}', 'codex', '{PROJECT_ID}', 'active', 1);
         INSERT INTO tasks (id, project_id, parent_task_id, claimed_by_session_id, title, priority,
                            task_type, review_status, category, review_fail_count, seq_num,
                            path_cache, labels, created_at, updated_at)
         VALUES ('{PARENT}', '{PROJECT_ID}', NULL, NULL, 'Parent', 2, 'epic', 'pending',
                 'code', 0, 1, '1', '[]', NOW(), NOW()),
                ('{CHILD}', '{PROJECT_ID}', '{PARENT}', '{HOLDER}', 'Child', 2, 'task', 'pending',
                 'code', 0, 2, '1.2', '[]', NOW(), NOW());"
    ))
    .expect("seed a parent and its only open child");
    let variables = json!({
        "claimed_tasks": {CHILD: "#2"},
        "active_task_id": CHILD,
        "task_claimed": true,
        "task_has_commits": false,
    });
    db.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&HOLDER, &variables.to_string()],
    )
    .expect("seed the isolated session's claim variables");

    let response = agent()
        .request(
            "DELETE",
            &format!("{}/api/tasks/{CHILD}", daemon.front_door()),
        )
        .set(
            "Authorization",
            &format!("Bearer {}", daemon.operator_key()),
        )
        .call()
        .expect("public DELETE succeeds");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.into_json::<Value>().expect("delete response"),
        json!({"deleted": true, "id": CHILD})
    );

    // Python leaves this claim entry behind. Its HTTP 200 must not pass the native witness.
    let stored = db
        .query_one(
            "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
            &[&HOLDER],
        )
        .expect("read the holder's variables");
    let variables: Value = serde_json::from_str(stored.get(0)).expect("holder variables are JSON");
    assert_eq!(
        variables["claimed_tasks"],
        json!({}),
        "native DELETE must release the child claim"
    );
    assert!(
        db.query_opt("SELECT id FROM tasks WHERE id = $1::text::uuid", &[&CHILD])
            .expect("read child row")
            .is_none(),
        "the deleted child must be absent"
    );
    let parent = db
        .query_one(
            "SELECT closed_at IS NOT NULL, closed_reason, closed_in_session_id::text
             FROM tasks WHERE id = $1::text::uuid",
            &[&PARENT],
        )
        .expect("read the vacated parent");
    assert_eq!(
        (
            parent.get::<_, bool>(0),
            parent.get::<_, Option<String>>(1),
            parent.get::<_, Option<String>>(2),
        ),
        (true, Some("done".into()), None),
        "the production evaluator must close the vacated parent"
    );
    drop(db);
    daemon.teardown().expect("teardown isolated daemon");
}
