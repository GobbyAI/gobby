use super::*;
use crate::ws_turn::{TurnOwner, TurnUsage};

async fn finish(pool: &Arc<Pool>, completion: TurnCompletion) -> Result<Value> {
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    *rig.fake.completion.lock().unwrap() = Some(completion);
    let host: Arc<dyn TurnHost> = rig.hosts.clone();
    let receipt = rig
        .runtime
        .launch_turn(
            &host,
            ID.into(),
            request("claude"),
            rig.connection.sender.clone(),
            TurnOwner::Connection(rig.connection.id),
        )
        .await
        .expect("fixture turn starts");
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.fake.finish.notify_one();
    assert!(tokio::time::timeout(WAIT, receipt).await??.is_ok());
    rig.frames()
        .into_iter()
        .find(|frame| frame["type"] == "chat_stream" && frame["done"] == true)
        .context("completion sends Done")
}

fn completion(sdk_session_id: &str) -> TurnCompletion {
    TurnCompletion {
        sdk_session_id: sdk_session_id.into(),
        tool_calls_count: 0,
        usage: None,
        context_window: None,
        duration_ms: None,
    }
}

#[tokio::test]
async fn completion_persists_sdk_usage_context_and_idle() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let session = Uuid::parse_str(SESSION)?;
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE sessions SET model = 'previous-model' WHERE id = $1",
            &[&session],
        )
        .await?;

    let done = finish(
        &pool,
        TurnCompletion {
            usage: Some(TurnUsage {
                input_tokens: Some(12),
                total_input_tokens: Some(17),
                output_tokens: Some(8),
                cache_creation_input_tokens: Some(3),
                cache_read_input_tokens: Some(2),
            }),
            context_window: Some(32_768),
            ..completion("exact-SDK:id")
        },
    )
    .await?;
    let row = client
        .query_one(
            "SELECT external_id, status, model, usage_input_tokens::bigint, usage_output_tokens::bigint,
                    usage_cache_creation_tokens::bigint, usage_cache_read_tokens::bigint, context_window::bigint
             FROM sessions WHERE id = $1",
            &[&session],
        )
        .await?;
    assert_eq!(row.try_get::<_, &str>("external_id")?, "exact-SDK:id");
    assert_eq!(row.try_get::<_, &str>("status")?, "idle");
    assert_eq!(row.try_get::<_, &str>("model")?, "previous-model");
    assert_eq!(row.try_get::<_, i64>(3)?, 17);
    assert_eq!(row.try_get::<_, i64>(4)?, 8);
    assert_eq!(row.try_get::<_, i64>(5)?, 3);
    assert_eq!(row.try_get::<_, i64>(6)?, 2);
    assert_eq!(row.try_get::<_, i64>(7)?, 32_768);
    assert_eq!(done["sdk_session_id"], "exact-SDK:id");
    Ok(())
}

#[tokio::test]
async fn completion_omits_colliding_sdk_id_without_changing_either_row() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let session = Uuid::parse_str(SESSION)?;
    let other = Uuid::parse_str("22222222-0000-4000-8000-000000000002")?;
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, session_type)
             SELECT $2, 'claimed-sdk', machine_id, source, project_id, 2, 'idle', session_type
             FROM sessions WHERE id = $1",
            &[&session, &other],
        )
        .await?;

    let done = finish(
        &pool,
        TurnCompletion {
            context_window: Some(4096),
            ..completion("claimed-sdk")
        },
    )
    .await?;
    assert!(done.get("sdk_session_id").is_none());
    let rows = client
        .query(
            "SELECT external_id, status, context_window FROM sessions
             WHERE id IN ($1, $2) ORDER BY seq_num",
            &[&session, &other],
        )
        .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].try_get::<_, &str>(0)?, "storage-fixture");
    assert_eq!(rows[1].try_get::<_, &str>(0)?, "claimed-sdk");
    assert_eq!(rows[0].try_get::<_, &str>(1)?, "idle");
    assert_eq!(rows[1].try_get::<_, &str>(1)?, "idle");
    assert_eq!(rows[0].try_get::<_, Option<i32>>(2)?, Some(4096));
    assert_eq!(rows[1].try_get::<_, Option<i32>>(2)?, None);
    assert_history(&pool, SECRET).await?;
    Ok(())
}

#[tokio::test]
async fn completion_with_only_window_preserves_counters_and_rejects_invalid_sdk_id() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let session = Uuid::parse_str(SESSION)?;
    let client = pool.get().await?;
    client
        .execute(
            "UPDATE sessions SET usage_input_tokens = 13, usage_output_tokens = 7,
             usage_cache_creation_tokens = 5, usage_cache_read_tokens = 3, context_window = 4096
             WHERE id = $1",
            &[&session],
        )
        .await?;

    let done = finish(
        &pool,
        TurnCompletion {
            context_window: Some(8192),
            ..completion("refuse\0intact")
        },
    )
    .await?;
    assert!(done.get("sdk_session_id").is_none());
    assert_eq!(done["context_window"], 8192);
    let row = client
        .query_one(
            "SELECT external_id, usage_input_tokens::bigint, usage_output_tokens::bigint,
                    usage_cache_creation_tokens::bigint, usage_cache_read_tokens::bigint, context_window::bigint
             FROM sessions WHERE id = $1",
            &[&session],
        )
        .await?;
    assert_eq!(row.try_get::<_, &str>(0)?, "storage-fixture");
    assert_eq!(row.try_get::<_, i64>(1)?, 13);
    assert_eq!(row.try_get::<_, i64>(2)?, 7);
    assert_eq!(row.try_get::<_, i64>(3)?, 5);
    assert_eq!(row.try_get::<_, i64>(4)?, 3);
    assert_eq!(row.try_get::<_, i64>(5)?, 8192);
    Ok(())
}
