//! Publication receipts for native config PATCH, and the scope of a config write's secrets.

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Result, bail};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header::CONTENT_TYPE};
use gobby_core::family::FamilyContext;
use gobby_core::grant::deployment_token;
use gobby_core::route_family::RouteFamily;
use gobby_runtime::config_write::{self, ConfigWrite};
use gobby_runtime::secrets::SecretStore;
use gobby_runtime::validation::candidate::{ConfigPatch, SecretUpdate};
use gobby_runtime::{NativeConfigPatch, PUBLIC_CONFIG_VALUES_PATH, RuntimeFamily};
use serde_json::json;
use tokio::time::{Instant, interval, timeout};
use uuid::Uuid;

use super::common::{CONFIG_REVISION, api_key_admission, call, database_case, json_body, pool};

fn patch(revision: i64, backup_count: u8) -> Result<Request<Body>> {
    Ok(Request::builder()
        .method(Method::PATCH)
        .uri(PUBLIC_CONFIG_VALUES_PATH)
        .header(CONTENT_TYPE, "application/json")
        .extension(api_key_admission())
        .extension(NativeConfigPatch)
        .body(Body::from(
            json!({
                "expected_revision": revision,
                "values": {"logging.backup_count": backup_count},
            })
            .to_string(),
        ))?)
}

#[tokio::test]
async fn write_wait_answers_or_reports_reconcile_failed() -> Result<()> {
    assert_eq!(
        RuntimeFamily::DEFAULT_CONFIG_WRITE_WAIT,
        Duration::from_secs(65)
    );
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let token = deployment_token(home.path());
        db.seed_deployment(&token).await?;
        db.publish(&token, &json!({"logging.backup_count": 6}))
            .await?;
        let pool = pool(&db.url)?;
        let client = pool.get().await?;
        client
            .execute("UPDATE config_state SET revision = $1", &[&CONFIG_REVISION])
            .await?;
        let bound = Duration::from_secs(2);
        let family = RuntimeFamily::with_config_write_wait(pool, home.path().to_owned(), bound);
        let context = FamilyContext::unconfigured();
        <RuntimeFamily as RouteFamily<()>>::start(&family, &context)
            .await
            .expect("runtime starts with the fixture context");

        let revision = CONFIG_REVISION + 1;
        let mut answer = std::pin::pin!(call(&family, patch(CONFIG_REVISION, 7)?));
        let committed = async {
            let mut poll = interval(Duration::from_millis(10));
            loop {
                poll.tick().await;
                let row = client.query_one("SELECT revision FROM config_state", &[]).await?;
                if row.get::<_, i64>(0) == revision {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        };
        tokio::select! {
            response = &mut answer => bail!("PATCH answered before publication: {}", json_body(response).await),
            result = timeout(Duration::from_secs(5), committed) => result??,
        }
        if let Ok(response) = timeout(Duration::from_millis(150), &mut answer).await {
            bail!("PATCH answered before publication: {}", json_body(response).await);
        }
        client
            .execute(
                "UPDATE config_active_state SET revision = $2, state = state || $3::text::jsonb \
                 WHERE deployment_token = $1",
                &[
                    &token,
                    &revision,
                    &json!({"pending_restart_keys": ["logging.backup_count"]}).to_string(),
                ],
            )
            .await?;
        let response = timeout(Duration::from_secs(5), answer).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_body(response).await,
            json!({
                "committed": true,
                "revision": revision,
                "changed_keys": ["logging.backup_count"],
                "apply_status": "pending_restart",
                "pending_restart_keys": ["logging.backup_count"],
                "failed_live_keys": {},
            }),
        );
        assert_eq!(context.config_epoch().revision, revision);

        let started = Instant::now();
        let response = timeout(Duration::from_secs(5), call(&family, patch(revision, 8)?)).await?;
        assert!(started.elapsed() >= bound, "PATCH returned before its wait bound");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_body(response).await,
            json!({
                "committed": true,
                "revision": revision + 1,
                "changed_keys": ["logging.backup_count"],
                "apply_status": "reconcile_failed",
                "pending_restart_keys": [],
                "failed_live_keys": {
                    "logging.backup_count": {"revision": revision + 1, "subscriber": "runtime"},
                },
            }),
        );
        assert_eq!(context.config_epoch().revision, revision);
        Ok(())
    })
    .await
}

/// The public PATCH refuses secret keys, so this drives the writer behind it and behind the
/// secrets route.
#[tokio::test]
async fn secret_updates_use_scoped_secrets_set() -> Result<()> {
    database_case(async |db| {
        let home = tempfile::tempdir()?;
        let pool = pool(&db.url)?;
        let store = SecretStore::new(pool.clone(), home.path().to_owned());
        store.ensure_ready().await?;
        let project = Uuid::new_v4();
        db.seed_project(project).await?;
        store
            .set_in("mine", "project-value", "mcp_server", None, Some(project))
            .await?;
        let client = pool.get().await?;
        client
            .execute("UPDATE config_state SET revision = $1", &[&CONFIG_REVISION])
            .await?;

        for (revision, value) in [(CONFIG_REVISION, "first"), (CONFIG_REVISION + 1, "second")] {
            let update = SecretUpdate {
                plaintext: value.to_owned(),
                name: Some("mine".to_owned()),
                category: "general".to_owned(),
                description: None,
            };
            let patch = ConfigPatch {
                values: Vec::new(),
                unset: BTreeSet::new(),
                secrets: vec![("databases.qdrant.api_key".to_owned(), update)],
            };
            let write = ConfigWrite {
                patch: &patch,
                expected_revision: revision,
                source: "user",
                allow_internal: false,
                namespace: None,
            };
            config_write::commit(&pool, &store, &write).await?;
            assert!(
                store.secret("mine").await?.as_deref() == Some(value),
                "the config update is not stored as the global secret"
            );
            assert!(
                store.secret_scoped("mine", Some(project)).await?.as_deref()
                    == Some("project-value"),
                "the config update changed the project's secret"
            );
        }
        let rows: i64 = client
            .query_one("SELECT count(*) FROM secrets WHERE name = 'mine'", &[])
            .await?
            .get(0);
        assert_eq!(rows, 2, "a config update made a new row");
        Ok(())
    })
    .await
}
