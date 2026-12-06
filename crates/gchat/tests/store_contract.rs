use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

const HISTORY_SQL: &str =
    include_str!("../../../tests/contracts/v3/seeds/chat_history_get_full.sql");
const HISTORY_CASE: &str = include_str!("../../../tests/contracts/v3/chat_history_get_full.json");
const CONVERSATION: &str = "corpus-chat-read";

struct Fixture {
    client: Client,
    _database: RunDatabase,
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
        Ok(Some(Self {
            client,
            _database: database,
        }))
    }
}

// Keep the red adapter in the test target. A dormant checkout has no history service.
struct FixtureStore;

#[derive(Debug, PartialEq, Eq)]
enum SaveOutcome {
    Saved(Uuid),
    DuplicateSequence,
    CleanupFenceConflict { conversation: String, state: String },
}

impl FixtureStore {
    fn new(_db: &Fixture) -> Result<Self> {
        Ok(Self)
    }

    async fn history(&self, _conversation: &str, _after_seq: i32, _limit: i64) -> Result<Value> {
        Ok(json!({"messages": [], "max_seq": 0}))
    }

    async fn save(
        &self,
        _conversation: &str,
        _content: &str,
        _seq: Option<i32>,
    ) -> Result<Option<SaveOutcome>> {
        Ok(None)
    }
}

fn decode_optional_fields(
    _tool_calls: Option<&str>,
    _content_blocks: Option<&str>,
    _metadata: Option<&str>,
) -> Value {
    json!({})
}

#[tokio::test]
async fn history_page_max_and_timestamp() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(HISTORY_SQL).await?;
    let store = FixtureStore::new(&db)?;
    let case: Value = serde_json::from_str(HISTORY_CASE)?;
    let body = &case["response"]["body"];

    assert_eq!(store.history(CONVERSATION, 0, 500).await?, *body);
    assert_eq!(
        store.history(CONVERSATION, 1, 1).await?,
        json!({"messages": [body["messages"][1]], "max_seq": 3})
    );
    assert_eq!(
        store.history("empty-conversation", 0, 500).await?,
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
    let store = FixtureStore::new(&db)?;
    let body = store.history(CONVERSATION, 0, 500).await?;
    let first = &body["messages"][0];
    assert_eq!(first["seq"], 1, "SQL NULL fixture row must be returned");
    for key in ["tool_calls", "content_blocks", "metadata"] {
        assert!(first.get(key).is_none(), "SQL NULL must omit {key}");
        assert!(
            body["messages"][1].get(key).is_some(),
            "present {key} was lost"
        );
    }
    let body = store.history("json-falsy", 0, 500).await?;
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
    assert_eq!(
        decode_optional_fields(Some(""), Some(""), Some("")),
        json!({})
    );
    Ok(())
}

#[test]
fn history_json_decode_fallbacks() {
    assert_eq!(
        decode_optional_fields(Some("["), Some("}"), Some("not-json")),
        json!({"tool_calls": [], "content_blocks": [], "metadata": {}})
    );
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
    let store = FixtureStore::new(&db)?;
    let body = store.history("json-shapes", 0, 500).await?;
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
                (gen_random_uuid(), 'json-scalar', 'user', 1, 'true', '7', '-2'),
                (gen_random_uuid(), 'json-scalar', 'agent', 2, '-2', 'true', '7'),
                (gen_random_uuid(), 'json-scalar', 'agent', 3, '7', '-2', 'true')
            ",
        )
        .await?;
    let store = FixtureStore::new(&db)?;
    let body = store.history("json-scalar", 0, 500).await?;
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
async fn save_interleaves_with_python_on_existing_fence() -> Result<()> {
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
    let store = FixtureStore::new(&db)?;
    let save = store
        .save("shared-producers", "automatic insert", None)
        .await?;
    let sequences: Vec<i32> = db
        .client
        .query(
            "SELECT seq FROM chat_messages WHERE conversation_id = $1 ORDER BY seq",
            &[&"shared-producers"],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        sequences,
        [1, 2],
        "append must advance the existing conversation"
    );
    let stored_id: Uuid = db
        .client
        .query_one(
            "SELECT id FROM chat_messages WHERE conversation_id = $1 AND seq = 2",
            &[&"shared-producers"],
        )
        .await?
        .get(0);
    assert_eq!(save, Some(SaveOutcome::Saved(stored_id)));
    assert_eq!(
        store.save("shared-producers", "duplicate", Some(2)).await?,
        Some(SaveOutcome::DuplicateSequence)
    );

    for state in ["active", "terminal"] {
        db.client
            .execute(
                "UPDATE chat_attachment_cleanup_fences
                 SET state = $2, claimed_at = '2000-01-01T00:00:00Z'
                 WHERE scope_kind = 'conversation' AND scope_id = $1",
                &[&"shared-producers", &state],
            )
            .await?;
        assert_eq!(
            store.save("shared-producers", "fenced", None).await?,
            Some(SaveOutcome::CleanupFenceConflict {
                conversation: "shared-producers".to_owned(),
                state: state.to_owned(),
            })
        );
        let count: i64 = db
            .client
            .query_one(
                "SELECT count(*) FROM chat_messages WHERE conversation_id = $1",
                &[&"shared-producers"],
            )
            .await?
            .get(0);
        assert_eq!(count, 2, "{state} fence must prevent writes");
    }
    Ok(())
}
