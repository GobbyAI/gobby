use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_sessions::hub_reads::HubSessions;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;

use super::fixture_database::migrated_database;

const SERVER: &str = "gobby-hub";
const TOOL: &str = "list_cross_project_sessions";

#[test]
fn cross_project_sessions_match_tool_contract() {
    let url = database_url_for_tests().expect("isolated hub URL");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("isolated hub guard");
    let db = migrated_database(&guard).expect("migrated session listing fixture");
    let mut client = connect_readwrite_without_grant(db.url()).expect("fixture connection");
    client
        .batch_execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                ('50000000-0000-4000-8000-000000000071', 'sessions-hub@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('21000000-0000-4000-8000-000000000002', 'sessions-hub', '50000000-0000-4000-8000-000000000071');
             INSERT INTO projects (id, name) VALUES
                ('50caa475-21b6-5328-98a2-3f29f5c55cbb', 'sessions-hub-recorded'),
                ('50000000-0000-4000-8000-000000000072', 'sessions-hub-second');",
        )
        .expect("seed fixture owners");
    client
        .batch_execute(include_str!(
            "../../../tests/contracts/v3/seeds/sessions_mcp_cross_project_sessions.sql"
        ))
        .expect("seed recorded listing rows");
    client
        .batch_execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
             SELECT gen_random_uuid(), 'sessions-hub-older-' || n,
                    '21000000-0000-4000-8000-000000000002', 'codex',
                    '50000000-0000-4000-8000-000000000072', 'expired', n,
                    TIMESTAMPTZ '2099-01-01T00:00:00Z' - n * INTERVAL '1 hour',
                    TIMESTAMPTZ '2099-01-01T00:00:00Z' + n * INTERVAL '1 hour'
             FROM generate_series(1, 21) AS series(n);
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
             VALUES ('50000000-0000-4000-8000-000000000073', 'sessions-hub-system',
                     '21000000-0000-4000-8000-000000000002', 'system',
                     '50000000-0000-4000-8000-000000000072', 'expired', 22,
                     '2100-01-03T00:00:00Z', '2100-01-03T00:00:00Z');",
        )
        .expect("seed another project and a newer system row");
    drop(client);

    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-hub-fixture".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("fixture pool");
    let registry = ToolRegistry::new(vec![Box::new(HubSessions::new(Arc::new(pool)))])
        .expect("assemble dormant Sessions contribution");
    assert_eq!(
        registry
            .tools(SERVER)
            .map(|tool| tool.name())
            .collect::<Vec<_>>(),
        [TOOL],
        "the Sessions contribution supplies one hub tool",
    );
    let tool = registry.tool(SERVER, TOOL).expect("native listing tool");
    assert!(tool.read_only());
    assert_eq!(
        tool.input_schema(),
        &json!({
            "type": "object", "properties": {"limit": {"type": "integer", "default": 20}}, "required": [],
        })
    );

    let recorded: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/sessions_mcp_cross_project_sessions.json"
    ))
    .expect("recorded listing response");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    runtime.block_on(async {
        let call = |arguments| registry.call(SERVER, TOOL, ToolContext::default(), arguments);
        let pair = call(json!({"limit": 2}))
            .await
            .expect("recorded two newest");
        let mut expected = recorded["response"]["result"].clone();
        expected["success"] = json!(true);
        assert_eq!(pair, expected);

        let default = call(json!({})).await.expect("default limit");
        assert_eq!(default["success"], json!(true));
        assert_eq!(default["count"], json!(20));
        let rows = default["sessions"].as_array().expect("default rows");
        assert_eq!(rows.len(), 20);
        assert_eq!(
            &rows[..2],
            pair["sessions"].as_array().expect("recorded rows")
        );
        for row in &rows[2..] {
            assert_eq!(row.as_object().expect("session row").len(), 7);
            assert_eq!(
                row["project_id"],
                json!("50000000-0000-4000-8000-000000000072")
            );
            assert_eq!(row["source"], json!("codex"));
        }
        assert_eq!(rows[2]["created_at"], json!("2098-12-31T23:00:00+00:00"));
        assert_eq!(
            call(json!({"limit": 0})).await.expect("explicit zero"),
            json!({"success": true, "count": 0, "sessions": []}),
        );
        assert_eq!(
            call(json!({"limit": -1}))
                .await
                .expect("database error envelope"),
            json!({"success": false, "error": "LIMIT must not be negative"}),
        );
        assert!(matches!(
            call(json!({"limit": "two"})).await,
            Err(ToolError::InvalidArguments(_)),
        ));
    });
    drop(registry);
    db.teardown().expect("teardown session listing fixture");
}
