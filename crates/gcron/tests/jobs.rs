mod support;

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::domain_error::DomainErrorClass::{Conflict, Forbidden, Validation};
use gobby_cron::jobs::{JobPatch, JobQuery, Jobs, NewJob, SystemBookkeeping};
use gobby_cron::model::ActionType;
use gobby_cron::schedule::ScheduleType;
use serde_json::{Value, json};
use uuid::Uuid;

use support::{TestDb, fixed_now, seed_job, service_case};

fn interval(project_id: Uuid, name: &str) -> NewJob {
    NewJob {
        project_id,
        name: name.to_owned(),
        display_name: None,
        description: None,
        schedule_type: ScheduleType::Interval,
        cron_expr: None,
        interval_seconds: Some(30),
        run_at: None,
        timezone: "UTC".to_owned(),
        action_type: ActionType::Shell,
        action_config: serde_json::from_value(json!({"command": "true"})).expect("action map"),
        enabled: true,
    }
}

fn patch(value: Value) -> JobPatch {
    serde_json::from_value(value).expect("patch shape")
}

#[tokio::test]
async fn create_resolves_missing_and_invalid_timezones() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let mut stored_zone = None;
    for (id, timezone) in [
        ("service_create_timezone_omitted", ""),
        ("service_create_timezone_mars_olympus", "Mars/Olympus"),
    ] {
        let mut input = interval(fixture.project, id);
        input.schedule_type = ScheduleType::Cron;
        input.interval_seconds = None;
        input.cron_expr = Some("0 2 * * *".to_owned());
        input.timezone = timezone.to_owned();
        let job = Jobs::create(&fixture.pool, input, fixed_now()).await?;
        assert!(
            job.timezone.parse::<chrono_tz::Tz>().is_ok(),
            "{}",
            job.timezone
        );
        if let Some(zone) = stored_zone.replace(job.timezone.clone()) {
            assert_eq!(job.timezone, zone);
        }
        if std::env::var("TZ").as_deref() == Ok("Pacific/Chatham") {
            let recording = service_case(id);
            let expected = &recording["expect"]["result"]["job"];
            assert_eq!(json!(job.timezone), expected["timezone"]);
            assert_eq!(
                serde_json::to_value(job)?["next_run_at"],
                expected["next_run_at"]
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn crud_and_keyset_filters_match_service_vectors() -> Result<()> {
    let Some(mut fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let db = &mut fixture.client;
    let project = fixture.project;
    let other_project = fixture.other_project;
    let now = fixed_now();
    let interval_recording = service_case("service_create_interval");
    let expected = &interval_recording["expect"]["result"]["job"];
    let created = Jobs::create(&fixture.pool, interval(project, "keyset-created"), now).await?;
    assert_eq!(
        json!(created.interval_seconds),
        expected["interval_seconds"]
    );
    assert_eq!(
        serde_json::to_value(&created)?["next_run_at"],
        expected["next_run_at"]
    );
    assert_eq!(
        Jobs::get(db, project, &created.name)
            .await?
            .expect("resolved name")
            .id,
        created.id
    );
    assert_eq!(
        Jobs::get(db, project, &created.id)
            .await?
            .expect("resolved UUID")
            .name,
        created.name
    );
    assert!(Jobs::get(db, other_project, &created.id).await?.is_none());
    assert!(
        Jobs::get(db, project, "missing-identifier")
            .await?
            .is_none()
    );
    assert_eq!(
        Jobs::create(
            &fixture.pool,
            interval(other_project, "keyset-created"),
            now
        )
        .await
        .unwrap_err()
        .class(),
        Conflict
    );
    assert!(Jobs::delete(&fixture.pool, project, created.id.parse()?, None).await?);
    assert!(!Jobs::delete(&fixture.pool, project, created.id.parse()?, None).await?);

    let older = now - TimeDelta::days(1);
    let newer = now + TimeDelta::days(1);
    let tied_low = Uuid::from_u128(1);
    let tied_high = Uuid::from_u128(2);
    let old = Uuid::from_u128(3);
    seed_job(db, tied_low, project, "tied-low", false, now).await?;
    seed_job(db, old, project, "older", false, older).await?;
    seed_job(db, tied_high, project, "tied-high", false, now).await?;
    seed_job(
        db,
        Uuid::new_v4(),
        other_project,
        "foreign-new",
        false,
        newer,
    )
    .await?;
    let disabled = Uuid::new_v4();
    seed_job(db, disabled, project, "disabled-new", false, newer).await?;
    db.execute(
        "UPDATE cron_jobs SET enabled = false WHERE id = $1",
        &[&disabled],
    )
    .await?;
    for name in ["gobby:dispatcher", "gobby:codewiki-nightly:retired-fixture"] {
        seed_job(db, Uuid::new_v4(), project, name, true, newer).await?;
    }
    let query = || JobQuery {
        project_id: Some(project),
        enabled: Some(true),
        exclude_retired: true,
        limit: Some(1),
        ..JobQuery::default()
    };
    let first = Jobs::list(db, query()).await?;
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].id, tied_high.to_string());
    let new_after_page = Uuid::new_v4();
    seed_job(
        db,
        new_after_page,
        project,
        "inserted-after-page",
        false,
        newer,
    )
    .await?;
    let second = Jobs::list(
        db,
        JobQuery {
            cursor: first.next_cursor.as_deref(),
            ..query()
        },
    )
    .await?;
    assert_eq!(second.items[0].id, tied_low.to_string());
    let third = Jobs::list(
        db,
        JobQuery {
            cursor: second.next_cursor.as_deref(),
            ..query()
        },
    )
    .await?;
    assert_eq!(third.items[0].id, old.to_string());
    assert!(third.next_cursor.is_none());
    for invalid in [0, 201] {
        assert_eq!(
            Jobs::list(
                db,
                JobQuery {
                    limit: Some(invalid),
                    ..query()
                }
            )
            .await
            .unwrap_err()
            .class(),
            Validation
        );
    }
    assert_eq!(
        Jobs::list(
            db,
            JobQuery {
                cursor: Some("not/a/cursor"),
                ..query()
            }
        )
        .await
        .unwrap_err()
        .class(),
        Validation
    );

    db.execute(
        "DELETE FROM cron_jobs WHERE project_id = $1",
        &[&other_project],
    )
    .await?;
    let recording = service_case("service_list_fifty_five_jobs");
    let count = recording["kwargs"]["count"]
        .as_u64()
        .expect("recorded row count");
    for index in 0..count {
        seed_job(
            db,
            Uuid::new_v4(),
            other_project,
            &format!("listed-{index:02}"),
            false,
            older + TimeDelta::seconds(i64::try_from(index)?),
        )
        .await?;
    }
    let first = Jobs::list(
        db,
        JobQuery {
            project_id: Some(other_project),
            ..JobQuery::default()
        },
    )
    .await?;
    let expected = &recording["expect"]["result"];
    assert_eq!(json!(first.items.len()), expected["count"]);
    assert_eq!(
        json!(
            first
                .items
                .iter()
                .map(|job| format!("job:{}", job.name))
                .collect::<Vec<_>>()
        ),
        expected["jobs"]
    );
    let last = Jobs::list(
        db,
        JobQuery {
            project_id: Some(other_project),
            cursor: first.next_cursor.as_deref(),
            ..JobQuery::default()
        },
    )
    .await?;
    assert_eq!(
        last.items.len(),
        usize::try_from(count)? - first.items.len()
    );
    assert!(last.next_cursor.is_none());
    Ok(())
}

#[tokio::test]
async fn patch_merges_locked_state_and_distinguishes_null() -> Result<()> {
    let Some(mut fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let id = Uuid::new_v4();
    let project = fixture.project;
    let now = fixed_now();
    seed_job(
        &fixture.client,
        id,
        project,
        "gobby:synthetic-job",
        false,
        now,
    )
    .await?;
    let first = Jobs::patch(
        &fixture.pool,
        project,
        id,
        patch(
            json!({"schedule_type": "interval", "description": "old", "display_name": " Custom "}),
        ),
        now,
    )
    .await?;
    assert_eq!(first.interval_seconds, Some(90));
    assert_eq!(first.display_name.as_deref(), Some("Custom"));
    let cleared = Jobs::patch(
        &fixture.pool,
        project,
        id,
        patch(json!({"description": null, "display_name": " ", "cron_expr": null})),
        now,
    )
    .await?;
    assert_eq!(cleared.description, None);
    assert_eq!(cleared.display_name, None);
    let stored_name: Option<String> = fixture
        .client
        .query_one("SELECT display_name FROM cron_jobs WHERE id = $1", &[&id])
        .await?
        .get(0);
    assert_eq!(stored_name, None);
    for invalid in [
        json!({}),
        json!({"name": null}),
        json!({"interval_seconds": null}),
        json!({"timezone": null}),
        json!({"schedule_type": "cron", "cron_expr": "61 * * * *"}),
    ] {
        assert_eq!(
            Jobs::patch(&fixture.pool, project, id, patch(invalid), now)
                .await
                .unwrap_err()
                .class(),
            Validation
        );
    }
    let stored = Jobs::get(&fixture.client, project, &id.to_string())
        .await?
        .expect("stored job");
    assert_eq!(
        serde_json::to_value(stored)?,
        serde_json::to_value(cleared)?
    );

    let competing = fixture.pool.clone();
    let reader = fixture.connect().await?;
    let pid: i32 = competing
        .get()
        .await?
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let tx = fixture.client.transaction().await?;
    tx.execute(
        "UPDATE cron_jobs SET interval_seconds = 120 WHERE id = $1",
        &[&id],
    )
    .await?;
    let mut edit = tokio::spawn(async move {
        Jobs::patch(
            &competing,
            project,
            id,
            patch(json!({"timezone": "Pacific/Chatham"})),
            now,
        )
        .await
    });
    tokio::select! {
        result = &mut edit => panic!("schedule edit passed the held row lock: {result:?}"),
        result = async {
            loop {
                let blocked: bool = reader.query_one("SELECT cardinality(pg_blocking_pids($1)) > 0", &[&pid]).await?.get(0);
                if blocked { return Ok::<(), tokio_postgres::Error>(()); }
                tokio::task::yield_now().await;
            }
        } => result?,
    }
    tx.commit().await?;
    let changed = edit.await??;
    assert_eq!(changed.interval_seconds, Some(120));
    assert_eq!(changed.timezone, "Pacific/Chatham");
    assert_eq!(changed.next_run_at, Some(now + TimeDelta::seconds(120)));
    Ok(())
}

#[tokio::test]
async fn protected_and_retired_rows_keep_policy() -> Result<()> {
    let Some(mut fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let db = &mut fixture.client;
    let project = fixture.project;
    let now = fixed_now();
    let system = Uuid::new_v4();
    let retired = Uuid::new_v4();
    seed_job(db, system, project, "gobby:synthetic-system", true, now).await?;
    seed_job(
        db,
        retired,
        project,
        "gobby:codewiki-nightly:retired-fixture",
        false,
        now,
    )
    .await?;
    assert_eq!(
        Jobs::patch(
            &fixture.pool,
            project,
            system,
            patch(json!({"action_config": {"command": "false"}})),
            now
        )
        .await
        .unwrap_err()
        .class(),
        Forbidden
    );
    let edited = Jobs::patch(
        &fixture.pool,
        project,
        system,
        patch(json!({"interval_seconds": 200, "display_name": "Adjusted schedule"})),
        now,
    )
    .await?;
    assert!(edited.is_system);
    assert_eq!(edited.interval_seconds, Some(200));
    assert_eq!(edited.next_run_at, Some(now + TimeDelta::seconds(200)));
    assert_eq!(edited.display_name.as_deref(), Some("Adjusted schedule"));
    assert_eq!(
        Jobs::toggle(&fixture.pool, project, system, now)
            .await
            .unwrap_err()
            .class(),
        Forbidden
    );
    assert_eq!(
        Jobs::delete(&fixture.pool, project, system, None)
            .await
            .unwrap_err()
            .class(),
        Forbidden
    );
    db.execute(
        "UPDATE cron_jobs SET enabled = false WHERE id = $1",
        &[&retired],
    )
    .await?;
    assert_eq!(
        Jobs::toggle(&fixture.pool, project, retired, now)
            .await
            .unwrap_err()
            .class(),
        Forbidden
    );
    assert!(
        Jobs::list(
            db,
            JobQuery {
                project_id: Some(project),
                exclude_retired: true,
                ..JobQuery::default()
            }
        )
        .await?
        .items
        .iter()
        .all(|job| job.id != retired.to_string())
    );
    Ok(())
}

#[tokio::test]
async fn parked_system_rows_survive_reconciliation() -> Result<()> {
    let Some(mut fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let project = fixture.project;
    let db = &mut fixture.client;
    let id = Uuid::new_v4();
    let now = fixed_now();
    let name = "gobby:synthetic-parked";
    seed_job(db, id, project, name, true, now).await?;
    let parked = Jobs::park(&fixture.pool, id, now).await?;
    assert!(parked.enabled && parked.next_run_at.is_none());
    let observed = Jobs::update_system_bookkeeping(
        &fixture.pool,
        id,
        SystemBookkeeping {
            last_run_at: Some(Some(now)),
            last_status: Some(Some("failed".to_owned())),
            consecutive_failures: Some(2),
            ..SystemBookkeeping::default()
        },
        now,
    )
    .await?;
    assert_eq!(observed.last_run_at, Some(now));
    assert_eq!(observed.last_status.as_deref(), Some("failed"));
    assert_eq!(observed.consecutive_failures, 2);
    assert_eq!(observed.next_run_at, None);
    let mut definition = interval(project, name);
    definition.interval_seconds = Some(120);
    let reconciled = Jobs::reconcile_system_definition(&fixture.pool, definition, now).await?;
    assert_eq!(reconciled.id, id.to_string());
    assert_eq!(reconciled.interval_seconds, Some(120));
    assert!(reconciled.enabled && reconciled.next_run_at.is_none());
    assert_eq!(reconciled.consecutive_failures, 2);
    assert_eq!(reconciled.last_status.as_deref(), Some("failed"));
    assert_eq!(
        Jobs::wake(&fixture.pool, id, now).await?.next_run_at,
        Some(now + TimeDelta::seconds(120))
    );
    let name = "gobby:synthetic-expired-definition";
    let mut expired = interval(project, name);
    expired.schedule_type = ScheduleType::Once;
    expired.interval_seconds = None;
    expired.run_at = Some(now - TimeDelta::hours(1));
    assert_eq!(
        Jobs::reconcile_system_definition(&fixture.pool, expired, now)
            .await
            .unwrap_err()
            .class(),
        Validation
    );
    assert!(Jobs::get(db, project, name).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn toggle_without_future_schedule_preserves_row() -> Result<()> {
    let Some(mut fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let project = fixture.project;
    let db = &mut fixture.client;
    let now = fixed_now();
    let id = Uuid::new_v4();
    let at: DateTime<Utc> = now - TimeDelta::hours(1);
    db.execute(
        "INSERT INTO cron_jobs (id, project_id, name, schedule_type, run_at,
          action_type, action_config, enabled, updated_at) VALUES
          ($1, $2, 'past-once', 'once', $3, 'shell', '{}', false, $3)",
        &[&id, &project, &at],
    )
    .await?;
    assert_eq!(
        Jobs::toggle(&fixture.pool, project, id, now)
            .await
            .unwrap_err()
            .class(),
        Validation
    );
    let row = db
        .query_one(
            "SELECT enabled, next_run_at, updated_at FROM cron_jobs WHERE id = $1",
            &[&id],
        )
        .await?;
    assert!(!row.get::<_, bool>(0));
    assert_eq!(row.get::<_, Option<DateTime<Utc>>>(1), None);
    assert_eq!(row.get::<_, DateTime<Utc>>(2), at);
    Ok(())
}
