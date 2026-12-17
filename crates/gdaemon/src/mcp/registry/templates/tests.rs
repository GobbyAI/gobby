use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Pool, SecretStore, expand_instance, reconcile_startup};
use crate::mcp::registry::{get_by_id, tests::registry_database};

async fn seed_instance(pool: &Pool, name: &str, definition: Value) -> Result<(Uuid, Uuid)> {
    let definition_name = definition["name"]
        .as_str()
        .context("fixture template name")?;
    let connection = pool.get().await?;
    let row = connection
        .query_one(
            "INSERT INTO mcp_server_templates
                 (id, name, project_id, owner, enabled, definition, definition_hash)
             SELECT gen_random_uuid(), $1, id, 'gobby', true, $2, 'fixture-template' FROM projects
             WHERE id = '00000000-0000-0000-0000-000000000002'
             RETURNING id, project_id",
            &[&definition_name, &definition],
        )
        .await?;
    let template: Uuid = row.get(0);
    let project: Uuid = row.get(1);
    let id: Uuid = connection
        .query_one(
            "INSERT INTO mcp_servers
                 (id, project_id, name, transport, command, enabled, description, template_id)
             VALUES (gen_random_uuid(), $1, $2, 'stdio', 'prior-command', false, 'instance summary', $3)
             RETURNING id",
            &[&project, &name, &template],
        )
        .await?
        .get(0);
    Ok((project, id))
}

#[tokio::test]
async fn instance_expansion_applies_template_fields_and_validates_values() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    let (project, id) = seed_instance(
        &pool,
        "custom-name",
        json!({"name": "template-with-values", "version": 2, "transport": "stdio",
               "command": "template-command", "description": "template summary",
               "args": ["run"], "params": [{"name": "mode", "arg_flag": "--mode", "required": true}]}),
    )
    .await?;
    let mut row = get_by_id(&pool, project, id)
        .await?
        .context("fixture instance")?;
    pool.transaction(None, async |transaction| -> Result<()> {
        let invalid = BTreeMap::from([("unexpected".into(), "ignore".into())]);
        let error = expand_instance(transaction, &mut row, &invalid).await.err();
        assert!(
            error.is_some(),
            "unknown template parameter must be refused"
        );
        assert_eq!(row.command.as_deref(), Some("prior-command"));
        let values = BTreeMap::from([("mode".into(), "safe".into())]);
        expand_instance(transaction, &mut row, &values).await?;
        Ok(())
    })
    .await?;
    assert_eq!(row.command.as_deref(), Some("template-command"));
    assert_eq!(row.args, Some(json!(["run", "--mode", "safe"])));
    assert_eq!(row.template_values, Some(json!({"mode": "safe"})));
    assert_eq!(row.name, "custom-name");
    assert!(!row.enabled);
    assert_eq!(row.description.as_deref(), Some("instance summary"));
    Ok(())
}

#[tokio::test]
async fn startup_refresh_preserves_instance_fields_and_reports_failed_expansion() -> Result<()> {
    let (_database, pool) = registry_database().await?;
    let pool = Arc::new(pool);
    let home = tempfile::tempdir()?;
    let secrets = SecretStore::new(Arc::clone(&pool), home.path().to_owned());
    let (project, valid) = seed_instance(
        &pool,
        "kept-instance",
        json!({"name": "updated-template", "version": 2, "transport": "stdio",
               "command": "updated-command"}),
    )
    .await?;
    let (_, invalid) = seed_instance(
        &pool,
        "failed-instance",
        json!({"name": "required-template", "version": 2, "transport": "stdio",
               "command": "should-not-apply", "params": [{"name": "required", "required": true}]}),
    )
    .await?;
    let (_, unsupported) = seed_instance(
        &pool,
        "unsupported-instance",
        json!({"name": "unsupported-template", "version": 2, "transport": "websocket",
               "url": "wss://fixture.invalid/mcp"}),
    )
    .await?;

    let report = reconcile_startup(&pool, &secrets).await;
    let refreshed = get_by_id(&pool, project, valid)
        .await?
        .context("refreshed row")?;
    assert_eq!(refreshed.command.as_deref(), Some("updated-command"));
    assert_eq!(refreshed.name, "kept-instance");
    assert!(!refreshed.enabled);
    assert_eq!(refreshed.description.as_deref(), Some("instance summary"));
    let failed = get_by_id(&pool, project, invalid)
        .await?
        .context("failed row")?;
    assert_eq!(failed.command.as_deref(), Some("prior-command"));
    assert_eq!(report.refreshed, 1);
    assert!(report.scan_error.is_none());
    assert_eq!(report.errors.len(), 2);
    assert_eq!(
        report
            .errors
            .get(&invalid.to_string())
            .map(|e| e.name.as_str()),
        Some("failed-instance")
    );
    let unsupported = get_by_id(&pool, project, unsupported)
        .await?
        .context("unsupported row")?;
    assert_eq!(unsupported.command.as_deref(), Some("prior-command"));
    assert_eq!(unsupported.transport, "stdio");
    assert!(report.errors.contains_key(&unsupported.id.to_string()));
    Ok(())
}
