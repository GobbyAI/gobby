use std::sync::Arc;

use anyhow::{Context, Result, bail};
use gobby_core::embedding_generation::EmbeddingGenerationState;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::GLOBAL_PROJECT_ID;
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::tests::registry_database;
use super::super::{ServerRow, get_by_id};
use super::{CachedTool, create, remove, replace_tools, update};

const PROJECT: Uuid = Uuid::from_u128(301);

fn server(project_id: Uuid) -> ServerRow {
    ServerRow {
        id: Uuid::new_v4(),
        project_id,
        name: "Shared".into(),
        transport: "stdio".into(),
        url: None,
        command: Some("fixture-command".into()),
        args: None,
        env: Some(json!({"TOKEN": "$secret:first"})),
        headers: None,
        enabled: true,
        description: None,
        requires_oauth: false,
        oauth_provider: None,
        connect_timeout: Some(30.0),
        template_id: None,
        template_values: None,
        runtime_hook: None,
    }
}

fn tool(name: &str) -> CachedTool {
    CachedTool {
        name: name.into(),
        description: Some("fixture tool".into()),
        input_schema: Some(json!({"type": "object"})),
    }
}

async fn tool_rows(pool: &Pool, server: Uuid) -> Result<Vec<(Uuid, String, Option<Value>)>> {
    pool.get()
        .await?
        .query(
            "SELECT id, name, input_schema FROM tools WHERE mcp_server_id = $1 ORDER BY name",
            &[&server],
        )
        .await?
        .into_iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
        .collect()
}

async fn changes(pool: &Pool) -> Result<Vec<(String, bool)>> {
    pool.get()
        .await?
        .query(
            "SELECT source_id, is_tombstone FROM embedding_projection_changes
             WHERE source_kind = 'tool' ORDER BY sequence",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

#[tokio::test]
async fn writes_scope_and_tool_changes_commit_together() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    let pool = Arc::new(pool);
    let global: Uuid = GLOBAL_PROJECT_ID.parse()?;
    pool.get()
        .await?
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'registry-global'),
             ($2, 'registry-project') ON CONFLICT (id) DO NOTHING",
            &[&global, &PROJECT],
        )
        .await?;
    let journal = EmbeddingGenerationState::new(Arc::clone(&pool));
    let global_row = server(global);
    let mut project_row = server(PROJECT);

    pool.transaction(None, async |tx| -> Result<()> {
        assert!(
            create(tx, &global_row).await?,
            "registry must create the exact scoped row"
        );
        assert!(!remove(tx, &journal, PROJECT, "sHaReD", global_row.id).await?);
        assert!(!update(tx, &project_row).await?);
        assert!(create(tx, &project_row).await?);
        let mut duplicate = server(PROJECT);
        duplicate.name = "SHARED".into();
        duplicate.env = Some(json!({"TOKEN": "$secret:losing"}));
        assert!(!create(tx, &duplicate).await?);
        let mut invalid = server(PROJECT);
        invalid.name = "invalid".into();
        invalid.transport = "websocket".into();
        invalid.url = Some("wss://fixture.invalid/mcp".into());
        assert!(create(tx, &invalid).await.is_err());
        invalid.transport = "http".into();
        invalid.url = Some("https://fixture-user@fixture.invalid/mcp".into());
        assert!(create(tx, &invalid).await.is_err());
        assert_eq!(
            replace_tools(tx, &journal, project_row.id, &[tool(" Old "), tool("OLD")])
                .await?
                .new
                .len(),
            1
        );
        Ok(())
    })
    .await?;

    let saved = get_by_id(&pool, PROJECT, project_row.id)
        .await?
        .context("saved project row")?;
    assert_eq!(saved.name, "shared");
    assert_eq!(saved.env, project_row.env);
    let old = tool_rows(&pool, project_row.id).await?;
    let [(old_id, old_name, old_schema)] = old.as_slice() else {
        bail!("expected exactly one cached tool");
    };
    assert_eq!(old_name, "Old");
    assert_eq!(old_schema, &Some(json!({"type": "object"})));
    let old_id = old_id.to_string();
    let created = changes(&pool).await?;
    assert_eq!(created, [(old_id.clone(), false)]);

    project_row.enabled = false;
    let rollback = pool
        .transaction(None, async |tx| -> Result<()> {
            assert!(update(tx, &project_row).await?);
            assert_eq!(
                replace_tools(tx, &journal, project_row.id, &[tool("New")])
                    .await?
                    .new
                    .len(),
                1
            );
            bail!("rollback witness")
        })
        .await;
    assert_eq!(
        rollback.expect_err("deliberate rollback").to_string(),
        "rollback witness"
    );
    assert!(
        get_by_id(&pool, PROJECT, project_row.id)
            .await?
            .context("preserved row")?
            .enabled
    );
    assert_eq!(tool_rows(&pool, project_row.id).await?, old);
    assert_eq!(changes(&pool).await?, created);

    pool.transaction(None, async |tx| -> Result<()> {
        assert!(update(tx, &project_row).await?);
        assert_eq!(
            replace_tools(tx, &journal, project_row.id, &[tool("New")])
                .await?
                .new
                .len(),
            1
        );
        Ok(())
    })
    .await?;
    assert!(
        !get_by_id(&pool, PROJECT, project_row.id)
            .await?
            .context("updated project row")?
            .enabled
    );
    let new_id = tool_rows(&pool, project_row.id).await?[0].0.to_string();
    assert_eq!(
        changes(&pool).await?,
        [
            (old_id.clone(), false),
            (old_id.clone(), true),
            (new_id.clone(), false)
        ]
    );

    let replacement = server(PROJECT);
    pool.transaction(None, async |tx| -> Result<()> {
        assert!(remove(tx, &journal, PROJECT, "SHARED", project_row.id).await?);
        assert!(create(tx, &replacement).await?);
        assert!(!remove(tx, &journal, PROJECT, "SHARED", project_row.id).await?);
        assert!(!update(tx, &project_row).await?);
        Ok(())
    })
    .await?;
    assert!(get_by_id(&pool, PROJECT, project_row.id).await?.is_none());
    assert!(get_by_id(&pool, PROJECT, global_row.id).await?.is_some());
    assert!(
        get_by_id(&pool, PROJECT, replacement.id)
            .await?
            .context("replacement row")?
            .enabled
    );
    assert!(tool_rows(&pool, project_row.id).await?.is_empty());
    assert_eq!(
        changes(&pool).await?,
        [
            (old_id.clone(), false),
            (old_id, true),
            (new_id.clone(), false),
            (new_id, true)
        ]
    );
    Ok(())
}
