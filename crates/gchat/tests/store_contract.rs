use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use gobby_chat::store::{self, NewMessage, StoreError};
use gobby_chat::wire::decode_optional_fields;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::{MissedTickBehavior, interval, timeout};
use tokio_postgres::{Client, NoTls};

const HISTORY_SQL: &str =
    include_str!("../../../tests/contracts/v3/seeds/chat_history_get_full.sql");
const HISTORY_CASE: &str = include_str!("../../../tests/contracts/v3/chat_history_get_full.json");
const CONVERSATION: &str = "corpus-chat-read";
const PYTHON_STORAGE: &str = r#"
import json
import os
import sys

from gobby.storage.chat_messages import get_messages, save_message
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.utils.datetime import to_json_safe

mode, conversation = sys.argv[1:]
db = PostgresHubDatabase(os.environ['DATABASE_URL'])
try:
    if mode == 'save':
        result = save_message(
            db, conversation_id=conversation, role='user', content='Python append',
            metadata_json=json.dumps({'producer': 'Python'}),
        )
    else:
        result = get_messages(db, conversation)
    print(json.dumps(to_json_safe(result)))
finally:
    db.close()
"#;

struct Fixture {
    client: Client,
    pool: Pool,
    database: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Option<Self>> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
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
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(connection);
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-chat-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(Some(Self {
            client,
            pool,
            database,
        }))
    }

    async fn history(&self, conversation: &str, after_seq: i32, limit: i64) -> Result<Value> {
        Ok(serde_json::to_value(
            store::history(&self.pool, conversation, after_seq, limit).await?,
        )?)
    }

    async fn python(&self, mode: &str, conversation: &str) -> Result<Value> {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let output = timeout(
            Duration::from_secs(20),
            Command::new("uv")
                .args([
                    "run",
                    "--no-sync",
                    "python",
                    "-c",
                    PYTHON_STORAGE,
                    mode,
                    conversation,
                ])
                .current_dir(repo)
                .env("DATABASE_URL", self.database.url())
                .env("GOBBY_TEST_PROTECT", "1")
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(
            output.status.success(),
            "Python chat storage failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

#[tokio::test]
async fn history_page_max_and_timestamp() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(HISTORY_SQL).await?;
    let case: Value = serde_json::from_str(HISTORY_CASE)?;
    let body = &case["response"]["body"];

    assert_eq!(db.history(CONVERSATION, 0, 500).await?, *body);
    assert_eq!(
        db.history(CONVERSATION, 1, 1).await?,
        json!({"messages": [body["messages"][1]], "max_seq": 3})
    );
    assert_eq!(
        db.history("empty-conversation", 0, 500).await?,
        json!({"messages": [], "max_seq": 0})
    );
    Ok(())
}

#[tokio::test]
async fn history_json_optional_keys() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(HISTORY_SQL).await?;
    db.client
        .batch_execute(
            r#"
            INSERT INTO chat_messages (
                id, conversation_id, role, seq, tool_calls_json, content_blocks_json, metadata_json
            ) VALUES
                (gen_random_uuid(), 'json-falsy', 'user', 1, 'null', 'false', '0'),
                (gen_random_uuid(), 'json-falsy', 'agent', 2, '""', 'null', 'false'),
                (gen_random_uuid(), 'json-falsy', 'agent', 3, '0', '""', 'null'),
                (gen_random_uuid(), 'json-falsy', 'agent', 4, 'false', '0', '""')
            "#,
        )
        .await?;
    let body = db.history(CONVERSATION, 0, 500).await?;
    let first = &body["messages"][0];
    assert_eq!(first["seq"], 1, "SQL NULL fixture row must be returned");
    for key in ["tool_calls", "content_blocks", "metadata"] {
        assert!(first.get(key).is_none(), "SQL NULL must omit {key}");
        assert!(
            body["messages"][1].get(key).is_some(),
            "present {key} was lost"
        );
    }
    let body = db.history("json-falsy", 0, 500).await?;
    let messages = body["messages"].as_array();
    assert_eq!(messages.map(Vec::len), Some(4));
    for message in messages.into_iter().flatten() {
        for key in ["tool_calls", "content_blocks", "metadata"] {
            assert!(
                message.get(key).is_none(),
                "falsy JSONB scalar must omit {key}"
            );
        }
    }
    let absent = decode_optional_fields(Some(json!("")), Some(json!("")), Some(json!("")));
    assert_eq!(serde_json::to_value(absent)?, json!({}));
    Ok(())
}

#[test]
fn history_json_decode_fallbacks() -> Result<()> {
    let invalid =
        decode_optional_fields(Some(json!("[")), Some(json!("}")), Some(json!("not-json")));
    assert_eq!(
        serde_json::to_value(invalid)?,
        json!({"tool_calls": [], "content_blocks": [], "metadata": {}})
    );
    Ok(())
}

#[tokio::test]
async fn history_json_valid_values_preserve_shape() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client
        .batch_execute(
            r#"
            INSERT INTO chat_messages (
                id, conversation_id, role, seq, tool_calls_json, content_blocks_json, metadata_json
            ) VALUES
                (gen_random_uuid(), 'json-shapes', 'user', 1, '[]', '{"nested": []}', '{}'),
                (gen_random_uuid(), 'json-shapes', 'agent', 2, '"[1]"', '"text"', '"null"'),
                (gen_random_uuid(), 'json-shapes', 'agent', 3, '"text"', '"true"', '"text"'),
                (gen_random_uuid(), 'json-shapes', 'agent', 4, '{"nested": []}', '{}', '[]'),
                (gen_random_uuid(), 'json-shapes', 'agent', 5, '{}', '[]', '{"nested": []}')
            "#,
        )
        .await?;
    let body = db.history("json-shapes", 0, 500).await?;
    let messages = &body["messages"];
    assert_eq!(messages.as_array().map(Vec::len), Some(5));
    assert_eq!(messages[0]["tool_calls"], json!([]));
    assert_eq!(messages[0]["content_blocks"], json!({"nested": []}));
    assert_eq!(messages[0]["metadata"], json!({}));
    assert_eq!(messages[1]["tool_calls"], json!([1]));
    assert_eq!(messages[1]["content_blocks"], json!([]));
    assert_eq!(messages[1].get("metadata"), Some(&Value::Null));
    assert_eq!(messages[2]["tool_calls"], json!([]));
    assert_eq!(messages[2]["content_blocks"], true);
    assert_eq!(messages[2]["metadata"], json!({}));
    assert_eq!(messages[3]["tool_calls"], json!({"nested": []}));
    assert_eq!(messages[3]["content_blocks"], json!({}));
    assert_eq!(messages[3]["metadata"], json!([]));
    assert_eq!(messages[4]["tool_calls"], json!({}));
    assert_eq!(messages[4]["content_blocks"], json!([]));
    assert_eq!(messages[4]["metadata"], json!({"nested": []}));
    Ok(())
}

#[tokio::test]
async fn history_json_nonstring_scalar_falls_back() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client
        .batch_execute(
            "
            INSERT INTO chat_messages (
                id, conversation_id, role, seq, tool_calls_json, content_blocks_json, metadata_json
            ) VALUES
                (gen_random_uuid(), 'json-scalar', 'user', 1, 'true', '1e400', '-2'),
                (gen_random_uuid(), 'json-scalar', 'agent', 2, '-2', 'true', '1e400'),
                (gen_random_uuid(), 'json-scalar', 'agent', 3, '1e400', '-2', 'true')
            ",
        )
        .await?;
    let body = db.history("json-scalar", 0, 500).await?;
    let messages = body["messages"].as_array();
    assert_eq!(messages.map(Vec::len), Some(3));
    for message in messages.into_iter().flatten() {
        assert_eq!(message["tool_calls"], json!([]));
        assert_eq!(message["content_blocks"], json!([]));
        assert_eq!(message["metadata"], json!({}));
    }
    Ok(())
}

#[tokio::test]
async fn save_in_joins_the_callers_transaction() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let message = NewMessage {
        conversation_id: CONVERSATION,
        role: "user",
        content: "part of the caller's transaction",
        seq: None,
        tool_calls: None,
        content_blocks: None,
        metadata: None,
    };
    let outcome: Result<()> = db
        .pool
        .transaction(None, async |tx| {
            let id = store::save_in(tx, &message).await?;
            let row = tx
                .query_opt(
                    "SELECT seq, content FROM chat_messages WHERE id = $1",
                    &[&id],
                )
                .await?
                .expect("the caller sees its append before committing");
            assert_eq!(row.try_get::<_, i32>("seq")?, 1);
            assert_eq!(row.try_get::<_, &str>("content")?, message.content);
            bail!("the caller rolled back");
        })
        .await;
    assert_eq!(
        outcome.expect_err("the caller rolled back").to_string(),
        "the caller rolled back"
    );
    assert_eq!(
        db.history(CONVERSATION, 0, 50).await?,
        json!({"messages": [], "max_seq": 0})
    );
    let id = db
        .pool
        .transaction(None, async |tx| store::save_in(tx, &message).await)
        .await?;
    let row = db
        .client
        .query_one("SELECT seq FROM chat_messages WHERE id = $1", &[&id])
        .await?;
    assert_eq!(row.try_get::<_, i32>("seq")?, 1);
    Ok(())
}

#[tokio::test]
async fn save_interleaves_with_python_on_existing_fence() -> Result<()> {
    const SHARED: &str = "shared-producers";
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client
        .batch_execute(
            "
            INSERT INTO chat_attachment_cleanup_fences (scope_kind, scope_id, state)
            VALUES ('conversation', 'shared-producers', 'idle');
            INSERT INTO chat_messages (id, conversation_id, role, content, seq)
            VALUES (gen_random_uuid(), 'shared-producers', 'user', 'existing message', 1);
            ",
        )
        .await?;
    let tool_calls = json!([{"name": "mixed_producer"}]);
    let content_blocks = json!([{"type": "text", "text": "Rust append"}]);
    let metadata = json!({"producer": "Rust"});
    let message = NewMessage {
        conversation_id: SHARED,
        role: "agent",
        content: "Rust append",
        seq: None,
        tool_calls: Some(&tool_calls),
        content_blocks: Some(&content_blocks),
        metadata: Some(&metadata),
    };
    let mut locker = db.pool.get().await?;
    let lock = locker.transaction().await?;
    lock.query_one(
        "SELECT state FROM chat_attachment_cleanup_fences
             WHERE scope_kind = 'conversation' AND scope_id = $1 FOR UPDATE",
        &[&SHARED],
    )
    .await?;
    let release = async {
        timeout(Duration::from_secs(12), async {
            // Both actual producers must reach the held fence before either may append.
            let mut observations = interval(Duration::from_millis(20));
            observations.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                observations.tick().await;
                let waiting: i64 = db
                    .client
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event_type = 'Lock'
                           AND query LIKE '%chat_attachment_cleanup_fences%'",
                        &[],
                    )
                    .await?
                    .get(0);
                if waiting == 2 {
                    return Ok::<(), tokio_postgres::Error>(());
                }
            }
        })
        .await??;
        lock.commit().await?;
        Ok::<(), anyhow::Error>(())
    };
    let rust_append = async { Ok::<_, anyhow::Error>(store::save(&db.pool, &message).await?) };
    let (rust_id, python_id, ()) =
        tokio::try_join!(rust_append, db.python("save", SHARED), release)?;
    drop(locker);

    let rust_id = json!(rust_id);
    assert_ne!(rust_id, python_id);
    let python_page = db.python("read", SHARED).await?;
    let native_page = db.history(SHARED, 0, 500).await?;
    assert_eq!(native_page["max_seq"], 3);
    for (index, seq) in [1, 2, 3].into_iter().enumerate() {
        assert_eq!(python_page[index]["seq"], seq);
        assert_eq!(
            native_page["messages"][index]["id"],
            python_page[index]["id"]
        );
    }
    let rust_row = [&python_page[1], &python_page[2]]
        .into_iter()
        .find(|row| row["id"] == rust_id)
        .expect("Python history must contain the Rust message");
    assert_eq!(rust_row["content"], "Rust append");
    assert_eq!(rust_row["tool_calls"], tool_calls);
    assert_eq!(rust_row["content_blocks"], content_blocks);
    assert_eq!(rust_row["metadata"], metadata);
    let python_row = [&native_page["messages"][1], &native_page["messages"][2]]
        .into_iter()
        .find(|row| row["id"] == python_id)
        .expect("Rust history must contain the Python message");
    assert_eq!(python_row["content"], "Python append");
    assert_eq!(python_row["metadata"], json!({"producer": "Python"}));

    let duplicate = NewMessage {
        seq: Some(2),
        ..message
    };
    assert!(matches!(
        store::save(&db.pool, &duplicate).await,
        Err(StoreError::DuplicateSequence { conversation, seq: 2, .. }) if conversation == SHARED
    ));

    for state in ["active", "terminal"] {
        db.client
            .execute(
                "UPDATE chat_attachment_cleanup_fences
                 SET state = $2, claimed_at = '2000-01-01T00:00:00Z'
                 WHERE scope_kind = 'conversation' AND scope_id = $1",
                &[&SHARED, &state],
            )
            .await?;
        assert!(matches!(
            store::save(&db.pool, &message).await,
            Err(StoreError::CleanupFenceConflict { conversation, state: stored_state })
                if conversation == SHARED && stored_state == state
        ));
        let count: i64 = db
            .client
            .query_one(
                "SELECT count(*) FROM chat_messages WHERE conversation_id = $1",
                &[&SHARED],
            )
            .await?
            .get(0);
        assert_eq!(count, 3, "{state} fence must prevent writes");
    }
    let empty = NewMessage {
        conversation_id: "",
        seq: Some(4),
        ..message
    };
    let empty_id = store::save(&db.pool, &empty).await?;
    assert_eq!(
        db.history("", 0, 500).await?["messages"][0]["id"],
        json!(empty_id)
    );
    let empty_fence = db
        .client
        .query_opt(
            "SELECT state FROM chat_attachment_cleanup_fences
             WHERE scope_kind = 'conversation' AND scope_id = ''",
            &[],
        )
        .await?;
    assert!(empty_fence.is_none());
    Ok(())
}

/// A daemon whose lease was superseded or revoked deletes no message of the conversation. The
/// daemon that holds the lease deletes them and counts them.
#[tokio::test]
async fn history_is_deleted_only_under_the_lease() -> Result<()> {
    const DEPLOYMENT: &str = "chat-lease-fixture";
    const LEASED: &str = "leased-conversation";
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client
        .batch_execute(
            "
            INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
            VALUES ('chat-lease-fixture', 1, 'synthetic');
            INSERT INTO chat_messages (id, conversation_id, role, content, seq)
            VALUES (gen_random_uuid(), 'leased-conversation', 'user', 'first', 1),
                   (gen_random_uuid(), 'leased-conversation', 'agent', 'second', 2);
            ",
        )
        .await?;
    let before = db.history(LEASED, 0, 500).await?;

    db.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    db.client
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    let superseded = store::delete(&db.pool, LEASED).await;
    assert_eq!(db.history(LEASED, 0, 500).await?, before, "superseded");
    assert!(
        matches!(
            superseded,
            Err(StoreError::Transaction(TransactionError::Stale(_)))
        ),
        "superseded: {superseded:?}"
    );

    db.pool.revoke_fence();
    let revoked = store::delete(&db.pool, LEASED).await;
    assert_eq!(db.history(LEASED, 0, 500).await?, before, "revoked");
    assert!(
        matches!(
            revoked,
            Err(StoreError::Transaction(TransactionError::Stale(_)))
        ),
        "revoked: {revoked:?}"
    );

    db.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    assert_eq!(store::delete(&db.pool, LEASED).await?, 2);
    Ok(())
}
