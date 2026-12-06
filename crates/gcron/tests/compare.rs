#![allow(dead_code)]

mod support;
use support::TestDb;
#[path = "support/http.rs"]
mod http;

use anyhow::{Context, Result};
use axum::http::StatusCode;
use gobby_core::route_family::{ProxiedCheck, RouteFamily};
use gobby_cron::admission::ManualAdmission;
use gobby_cron::scheduler::{Scheduler, SchedulerConfig};
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn compare_is_side_effect_free_and_race_aware() -> Result<()> {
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

    let mut tampered = original;
    tampered["job"]["description"] = json!("SENSITIVE tampered text");
    let changed = serde_json::to_vec(&tampered)?;
    let check = route
        .check_proxied(&parts, &[], StatusCode::OK, &changed)
        .await;
    let ProxiedCheck::Mismatch(reason) = check else {
        anyhow::bail!("tampered toggle response was not detected: {check:?}")
    };
    assert!(!reason.contains("SENSITIVE"));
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

    db.client.execute("UPDATE cron_jobs SET description = 'concurrent edit', updated_at = updated_at + interval '1 second' WHERE id = $1", &[&id]).await?;
    let advanced: String = db.client.query_one(lookup, &[&id]).await?.get(0);
    assert_eq!(
        route
            .check_proxied(&parts, &[], StatusCode::OK, &bytes)
            .await,
        ProxiedCheck::Skipped
    );
    let after = db.client.query_one(lookup, &[&id]).await?;
    assert_eq!(
        after.get::<_, String>(0),
        advanced,
        "race check changed the newer row"
    );
    assert!(!after.get::<_, bool>(1));
    Ok(())
}

#[tokio::test]
async fn manual_run_compare_only_observes_committed_run() -> Result<()> {
    let Some(db) = TestDb::open().await? else {
        return Ok(());
    };
    let case = http::Case::http("run_shell")?;
    case.seed_identity(&db).await?;
    let mut writer = db.connect().await?;
    let mut scheduler = Scheduler::new(http::MACHINE, Uuid::new_v4());
    let now = support::fixed_now();
    scheduler.reconcile(&mut writer, now).await?;
    case.seed_rows(&db).await?;
    let parts = case.request()?.into_parts().0;
    let job: Uuid = parts
        .uri
        .path()
        .split('/')
        .nth(4)
        .context("job in fixture route")?
        .parse()?;
    let result = scheduler
        .manual(
            &mut writer,
            case.project,
            job,
            &SchedulerConfig::default(),
            now,
        )
        .await?;
    let ManualAdmission::Admitted(claim) = result else {
        anyhow::bail!("fixture run must admit")
    };
    let run: Uuid = claim.run.id.parse()?;
    let response = json!({"status": "success", "run": claim.run});
    let family = http::family(&db)?;
    let route: &dyn RouteFamily<()> = &family;
    let compare = |body| {
        let parts = &parts;
        async move {
            let bytes = serde_json::to_vec(&body)?;
            Ok::<_, serde_json::Error>(
                route
                    .check_proxied(parts, &[], StatusCode::OK, &bytes)
                    .await,
            )
        }
    };
    assert_eq!(compare(response.clone()).await?, ProxiedCheck::Verified);
    let mut tampered = response.clone();
    tampered["run"]["cron_job_id"] = json!(Uuid::new_v4().to_string());
    assert_eq!(
        compare(tampered).await?,
        ProxiedCheck::Mismatch("/run/cron_job_id".into())
    );

    assert_eq!(
        db.client
            .execute(
                "UPDATE cron_runs SET status = 'running' WHERE id = $1",
                &[&run],
            )
            .await?,
        1
    );
    let before: String = db
        .client
        .query_one("SELECT xmin::text FROM cron_runs WHERE id = $1", &[&run])
        .await?
        .try_get(0)?;
    assert_eq!(compare(response).await?, ProxiedCheck::Skipped);
    let stored = db
        .client
        .query_one("SELECT count(*), min(xmin::text) FROM cron_runs", &[])
        .await?;
    assert_eq!(stored.try_get::<_, i64>(0)?, 1);
    assert_eq!(stored.try_get::<_, String>(1)?, before);
    Ok(())
}
