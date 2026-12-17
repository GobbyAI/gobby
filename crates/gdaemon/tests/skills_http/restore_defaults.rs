//! The native restore-defaults route over synthetic embedded assets.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_core::schema::SchemaRunner;
use gobby_skills::family::SkillsFamily;
use gobby_skills::model::RegistryEvent;
use gobby_skills::registry::Registry;
use gobby_skills::scanner::Scanner;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tower_service::Service;

use super::replay::snapshot;

type Asset = (&'static str, &'static [u8]);
type Events = Arc<Mutex<Vec<RegistryEvent>>>;

const PATH: &str = "/api/skills/restore-defaults";
const CLOSED_DATABASE: &str = "postgresql://fixture:fixture@127.0.0.1:1/fixture";
const FIRST: Asset = (
    "skills/synthetic-first/SKILL.md",
    b"---\nname: synthetic-first\ndescription: First\n---\n\nFirst body.\n",
);
const ANOTHER: Asset = (
    "skills/synthetic-another/SKILL.md",
    b"---\nname: synthetic-another\ndescription: Another\n---\n\nBody.\n",
);
const REFUSED: Asset = (
    "skills/synthetic-refused/SKILL.md",
    b"---\nname: synthetic-refused\ndescription: Refused\n---\n\nBody.\n",
);

fn registry(url: &str) -> Result<(Arc<Registry>, Events)> {
    let events = Events::default();
    let observed = Arc::clone(&events);
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-skills-restore-defaults-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let registry = Registry::new(pool, move |event| {
        observed.lock().expect("test events lock").push(event);
    });
    Ok((Arc::new(registry), events))
}

fn isolated() -> Result<Option<(RunDatabase, postgres::Client)>> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let run = start_run_database(&guard)?;
    let mut db = connect_readwrite_without_grant(run.url())?;
    SchemaRunner::new(&mut db, "public")?
        .with_catalog_lock_wait(
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
            SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
        )
        .apply()?;
    Ok(Some((run, db)))
}

async fn restore(family: &SkillsFamily, admission: Admission) -> Result<(StatusCode, Value)> {
    send(family, Method::POST, PATH, admission, None).await
}

async fn send(
    family: &SkillsFamily,
    method: Method,
    uri: &str,
    admission: Admission,
    payload: Option<Value>,
) -> Result<(StatusCode, Value)> {
    let mut router: Router = family.router();
    let body = payload.map_or_else(Body::empty, |payload| Body::from(payload.to_string()));
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(admission)
        .body(body)?;
    let response = router.call(request).await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), 64 * 1024).await?;
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body)?
    };
    Ok((status, body))
}

fn operator() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: "fixture-user".into(),
        machine_id: "fixture-machine".into(),
        key_id: "fixture-key".into(),
    })
}

fn counts(synced: usize, skipped: usize) -> Value {
    json!({
        "success": true,
        "synced": synced,
        "updated": 0,
        "skipped": skipped,
        "orphaned": 0,
        "purged_project_overrides": 0,
        "requirements_updated": 0,
        "errors": [],
        "warnings": [],
    })
}

#[tokio::test]
async fn restore_defaults_is_native_only_with_supplied_assets() -> Result<()> {
    let (registry, _) = registry(CLOSED_DATABASE)?;
    let claims = |family: &SkillsFamily, method: Method| -> Result<bool> {
        let (parts, ()) = Request::builder()
            .method(method)
            .uri(PATH)
            .body(())?
            .into_parts();
        Ok(<SkillsFamily as RouteFamily<()>>::claims(family, &parts))
    };
    assert!(!claims(&SkillsFamily::default(), Method::POST)?);
    let bound = SkillsFamily::default().with_bundled_assets(registry, vec![FIRST], || None);
    assert!(
        claims(&bound, Method::POST)?,
        "supplied assets select native"
    );
    assert!(!claims(&bound, Method::GET)?);
    Ok(())
}

#[tokio::test]
async fn restore_defaults_admits_only_unconfined_operators() -> Result<()> {
    // The database address is closed, so a caller who passed admission would get a 500.
    let (registry, events) = registry(CLOSED_DATABASE)?;
    let family = SkillsFamily::default().with_bundled_assets(registry, vec![FIRST], || None);
    for (admission, status) in [
        (Admission::Unauthenticated, StatusCode::UNAUTHORIZED),
        (
            Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: "fixture-user".into(),
                project_id: "fixture-project".into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            })),
            StatusCode::FORBIDDEN,
        ),
        (
            Admission::Admitted(Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: "fixture-session".into(),
                project_id: "fixture-project".into(),
                machine_id: "fixture-machine".into(),
                agent_run_id: None,
                managed_execution_id: None,
                exp: i64::MAX,
                iat: 0,
            })),
            StatusCode::FORBIDDEN,
        ),
    ] {
        assert_eq!(restore(&family, admission).await?.0, status);
    }
    assert!(events.lock().expect("test events lock").is_empty());
    Ok(())
}

#[test]
fn restore_defaults_answers_counts_and_rolls_back_every_failure() -> Result<()> {
    let Some((run, mut db)) = isolated()? else {
        return Ok(());
    };
    db.batch_execute(
        "CREATE FUNCTION refuse_synthetic_skill() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'private fixture diagnostic'; END $$;
         CREATE TRIGGER refuse_synthetic_skill BEFORE INSERT ON skills
             FOR EACH ROW WHEN (NEW.name = 'synthetic-refused')
             EXECUTE FUNCTION refuse_synthetic_skill();",
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (registry, events) = runtime.block_on(async { registry(run.url()) })?;
    let post = |files: Vec<Asset>| {
        let family =
            SkillsFamily::default().with_bundled_assets(Arc::clone(&registry), files, || None);
        runtime.block_on(restore(&family, operator()))
    };

    for expected in [counts(1, 0), counts(0, 1)] {
        assert_eq!(post(vec![FIRST])?, (StatusCode::OK, expected));
        assert_eq!(
            std::mem::take(&mut *events.lock().expect("test events lock")),
            [RegistryEvent::BulkChanged]
        );
    }

    // None of these sets holds the first skill, so a partial commit would retire it.
    let before = snapshot(&mut db)?;
    for (label, files) in [
        ("no assets", vec![]),
        (
            "no entry document",
            vec![("skills/synthetic-first/notes.txt", b"Text".as_slice())],
        ),
        (
            "database refusal after another write",
            vec![ANOTHER, REFUSED],
        ),
    ] {
        assert_eq!(
            post(files)?,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Internal server error"})
            ),
            "{label}"
        );
        assert_eq!(snapshot(&mut db)?, before, "{label}");
        assert!(
            events.lock().expect("test events lock").is_empty(),
            "{label}"
        );
    }
    drop(db);
    run.teardown()?;
    Ok(())
}

#[test]
fn restore_defaults_reads_the_size_limit_on_every_request() -> Result<()> {
    let Some((run, db)) = isolated()? else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (registry, _) = runtime.block_on(async { registry(run.url()) })?;
    // Zero stands for an unset limit; the family is bound once and never rebuilt.
    let limit = Arc::new(AtomicUsize::new(0));
    let reader = Arc::clone(&limit);
    let family = SkillsFamily::default().with_bundled_assets(registry, vec![FIRST], move || {
        Some(reader.load(Ordering::SeqCst)).filter(|limit| *limit > 0)
    });

    let (status, unset) = runtime.block_on(restore(&family, operator()))?;
    assert_eq!((status, &unset["warnings"]), (StatusCode::OK, &json!([])));
    // The document is ASCII, so its characters and bytes agree.
    let size = FIRST.1.len();
    limit.store(size - 1, Ordering::SeqCst);
    let (status, lowered) = runtime.block_on(restore(&family, operator()))?;
    assert_eq!(status, StatusCode::OK, "{lowered}");
    let prefix = format!(
        "gobby/install/shared/skills/synthetic-first/SKILL.md: {size} characters, {size} UTF-8 bytes; configured limit {}. Decompose",
        size - 1
    );
    let warnings = lowered["warnings"].as_array().cloned().unwrap_or_default();
    assert_eq!(warnings.len(), 1, "{lowered}");
    assert!(
        warnings[0]
            .as_str()
            .is_some_and(|warning| warning.starts_with(&prefix)),
        "{lowered}"
    );
    drop(db);
    run.teardown()?;
    Ok(())
}

#[test]
fn http_writes_refuse_the_bundled_ownership_marker() -> Result<()> {
    let Some((run, mut db)) = isolated()? else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (registry, events) = runtime.block_on(async { registry(run.url()) })?;
    let family = SkillsFamily::with_http_services(registry, Arc::new(Scanner::embedded()), None);
    let call = |method: Method, uri: &str, payload: Value| {
        runtime.block_on(send(&family, method, uri, operator(), Some(payload)))
    };
    let (status, created) = call(
        Method::POST,
        "/api/skills",
        json!({"name": "synthetic-user", "description": "Mine", "content": "Mine",
               "metadata": {"category": "synthetic"}}),
    )?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap_or_default().to_owned();
    events.lock().expect("test events lock").clear();

    // Runtime metadata that passes validation still carries the ownership marker,
    // which would let bundled reconciliation overwrite or retire a user's row.
    let marker = json!({"gobby": {"runtime": {"cli": {"bin": "synthetic-cli"}}}});
    let before = snapshot(&mut db)?;
    for (label, method, uri, payload) in [
        (
            "create",
            Method::POST,
            "/api/skills".to_owned(),
            json!({"name": "synthetic-claimed", "description": "Mine", "content": "Mine",
                   "metadata": marker}),
        ),
        (
            "update",
            Method::PUT,
            format!("/api/skills/{id}"),
            json!({"metadata": marker}),
        ),
    ] {
        let (status, body) = call(method, &uri, payload)?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("metadata.gobby")),
            "{label}: {body}"
        );
        assert_eq!(snapshot(&mut db)?, before, "{label}");
    }
    assert!(events.lock().expect("test events lock").is_empty());
    drop(db);
    run.teardown()?;
    Ok(())
}
