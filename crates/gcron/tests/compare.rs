#![allow(dead_code)]

mod support;
use support::TestDb;
#[path = "support/http.rs"]
mod http;

use anyhow::{Context, Result};
use axum::http::StatusCode;
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn compare_is_side_effect_free_and_race_aware() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("get_existing")?;
    case.seed(&db).await?;
    let family = http::family(&db)?;
    let route: &dyn RouteFamily<()> = &family;
    let parts = case.request()?.into_parts().0;
    let original = &case.fixture["response"]["body"];
    let bytes = serde_json::to_vec(original)?;
    assert_eq!(
        route
            .check_proxied(&parts, &[], StatusCode::OK, &bytes)
            .await,
        ProxiedCheck::Verified
    );
    let mut tampered = original.clone();
    tampered["job"]["description"] = json!("SENSITIVE tampered text");
    let changed = serde_json::to_vec(&tampered)?;
    let check = route
        .check_proxied(&parts, &[], StatusCode::OK, &changed)
        .await;
    let ProxiedCheck::Mismatch(reason) = check else {
        anyhow::bail!("tampered response was not detected: {check:?}")
    };
    assert!(!reason.contains("SENSITIVE"));
    let id: Uuid = original["job"]["id"]
        .as_str()
        .context("recorded job ID")?
        .parse()?;
    db.client.execute("UPDATE cron_jobs SET description = 'concurrent edit', updated_at = updated_at + interval '1 second' WHERE id = $1", &[&id]).await?;
    assert_eq!(
        route
            .check_proxied(&parts, &[], StatusCode::OK, &bytes)
            .await,
        ProxiedCheck::Skipped
    );

    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("toggle_disable")?;
    case.seed(&db).await?;
    let family = http::family(&db)?;
    let route: &dyn RouteFamily<()> = &family;
    let parts = case.request()?.into_parts().0;
    let mut original = case.fixture["response"]["body"].clone();
    let id: Uuid = original["job"]["id"]
        .as_str()
        .context("recorded job ID")?
        .parse()?;
    // Stand in for the Python dispatcher committing its one toggle.
    db.client.execute("UPDATE cron_jobs SET enabled = false, next_run_at = NULL, updated_at = '2026-12-01T12:00:00Z' WHERE id = $1", &[&id]).await?;
    original["job"]["updated_at"] = json!("2026-12-01T12:00:00+00:00");
    let bytes = serde_json::to_vec(&original)?;
    let lookup = "SELECT xmin::text, enabled FROM cron_jobs WHERE id = $1";
    let before: String = db.client.query_one(lookup, &[&id]).await?.get(0);
    assert_eq!(
        route
            .check_proxied(&parts, &[], StatusCode::OK, &bytes)
            .await,
        ProxiedCheck::Verified
    );
    let after = db.client.query_one(lookup, &[&id]).await?;
    assert_eq!(
        after.get::<_, String>(0),
        before,
        "comparison wrote a second row version"
    );
    assert!(
        !after.get::<_, bool>(1),
        "comparison flipped the job a second time"
    );
    Ok(())
}
