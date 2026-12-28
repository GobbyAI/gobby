use std::time::Duration;

use anyhow::Result;
use gobby_chat::hosts::launch::{LaunchHistory, SandboxPolicy};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::chat_launch::{load_launch_history, resolve_sandbox_snapshot};
use serde_json::{Value, json};
use uuid::Uuid;

#[tokio::test]
async fn chat_launch_history_pages_own_text_and_refuses_source_substitution() -> Result<()> {
    let Some(database) = super::fixture_database::ready_database() else {
        return Ok(());
    };
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-chat-launch-test".into(),
            acquire_timeout: Duration::from_secs(10),
        },
    )?;
    let target = TurnIdentity {
        conversation_id: "32000000-0000-4000-8000-000000000002".into(),
        project_id: "32000000-0000-4000-8000-000000000003".into(),
        session_id: "32000000-0000-4000-8000-000000000002".into(),
    };
    let source = "32000000-0000-4000-8000-000000000004";
    let machine = Uuid::parse_str("32000000-0000-4000-8000-000000000006")?;
    let client = pool.get().await?;
    client
        .batch_execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('32000000-0000-4000-8000-000000000005', 'chat-launch@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id)
             VALUES ('32000000-0000-4000-8000-000000000006', 'fixture', '32000000-0000-4000-8000-000000000005');
             INSERT INTO projects (id, name)
             VALUES ('32000000-0000-4000-8000-000000000003', 'fixture');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, session_type, status)
             VALUES
             ('32000000-0000-4000-8000-000000000002', 'web-chat-bootstrap:fixture-own',
              '32000000-0000-4000-8000-000000000006', 'claude', '32000000-0000-4000-8000-000000000003', 'web_chat', 'active'),
             ('32000000-0000-4000-8000-000000000004', 'web-chat-bootstrap:fixture-source',
              '32000000-0000-4000-8000-000000000006', 'claude', '32000000-0000-4000-8000-000000000003', 'web_chat', 'active');",
        )
        .await?;
    let empty = load_launch_history(&pool, machine, &target, None).await;

    client
        .execute(
            "INSERT INTO chat_messages (id, conversation_id, role, content, seq,
                 tool_calls_json, content_blocks_json, metadata_json)
             SELECT gen_random_uuid(), $1, 'user', 'line ' || n, n,
                 '[{\"fixture\":true}]', '[{\"fixture\":true}]', '{\"fixture\":true}'
             FROM generate_series(1, 513) AS n",
            &[&target.conversation_id],
        )
        .await?;
    client
        .execute(
            "INSERT INTO chat_messages (id, conversation_id, role, content, seq)
             VALUES (gen_random_uuid(), $1, 'user', 'source-only fixture', 1)",
            &[&source],
        )
        .await?;
    let own_history = load_launch_history(&pool, machine, &target, None).await;

    // Both conversations have readable history. A guarded source request
    // must also finish while PostgreSQL would block any history read.
    let (mut owner, connection) =
        tokio_postgres::connect(database.url(), tokio_postgres::NoTls).await?;
    let connection = tokio::spawn(connection);
    let lock = owner.transaction().await?;
    lock.batch_execute("LOCK TABLE chat_messages IN ACCESS EXCLUSIVE MODE")
        .await?;
    let source_result = tokio::time::timeout(
        Duration::from_secs(2),
        load_launch_history(&pool, machine, &target, Some(source)),
    )
    .await?;
    assert!(matches!(source_result, LaunchHistory::Unreadable));
    lock.rollback().await?;

    let mut foreign = target.clone();
    foreign.project_id = "32000000-0000-4000-8000-000000000099".into();
    assert!(!matches!(
        load_launch_history(&pool, machine, &foreign, None).await,
        LaunchHistory::Loaded(_)
    ));
    owner
        .batch_execute("ALTER TABLE session_variables RENAME TO fixture_unreadable_variables")
        .await?;
    assert!(matches!(
        load_launch_history(&pool, machine, &target, None).await,
        LaunchHistory::Unreadable
    ));
    owner
        .batch_execute("ALTER TABLE fixture_unreadable_variables RENAME TO session_variables")
        .await?;

    client
        .execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, '{\"_web_chat_cleared\":true}')",
            &[&target.session_id],
        )
        .await?;
    let cleared = load_launch_history(&pool, machine, &target, None).await;
    client
        .execute(
            "DELETE FROM session_variables WHERE session_id = $1::text::uuid",
            &[&target.session_id],
        )
        .await?;
    owner
        .batch_execute("ALTER TABLE chat_messages RENAME TO fixture_unreadable_history")
        .await?;
    assert!(matches!(
        load_launch_history(&pool, machine, &target, None).await,
        LaunchHistory::Unreadable
    ));
    owner
        .batch_execute("ALTER TABLE fixture_unreadable_history RENAME TO chat_messages")
        .await?;
    drop(owner);
    connection.await??;
    drop(client);
    drop(pool);
    database.teardown()?;

    let LaunchHistory::Loaded(messages) = own_history else {
        anyhow::bail!("own history should load");
    };
    assert_eq!(messages.len(), 513);
    for (index, message) in messages.iter().enumerate() {
        assert_eq!(message.role, "user");
        assert_eq!(message.content, format!("line {}", index + 1));
        assert!(message.optional.tool_calls.is_none());
        assert!(message.optional.content_blocks.is_none());
        assert!(message.optional.metadata.is_none());
    }
    assert!(matches!(empty, LaunchHistory::None));
    assert!(matches!(cleared, LaunchHistory::None));
    Ok(())
}

#[test]
fn chat_launch_sandbox_policy_requires_an_explicit_and_readable_snapshot() {
    let malformed = json!({"enabled": "fixture-private-value"});
    let cases: [Result<Option<&Value>, &str>; 3] =
        [Ok(None), Ok(Some(&malformed)), Err("fixture-private-value")];
    for stored in cases {
        assert_eq!(
            resolve_sandbox_snapshot("fixture-policy-hash", stored).err(),
            Some("Chat sandbox policy is unavailable")
        );
    }

    let disabled = json!({"enabled": false});
    let snapshot = resolve_sandbox_snapshot("fixture-policy-hash", Ok(Some(&disabled)))
        .expect("explicitly disabled policy");
    assert!(matches!(snapshot.policy, SandboxPolicy::Disabled));
    assert_eq!(snapshot.policy_hash, "fixture-policy-hash");
}
