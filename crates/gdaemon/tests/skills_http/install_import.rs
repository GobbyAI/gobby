use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::mcp::routing::{Backend, BackendTable};
use gobby_skills::family::{SKILLS, SkillsFamily};
use gobby_skills::install::{
    InstallFixture, InstallOrigin, InstallReceipt, InstallSnapshot, InstallSource,
};
use gobby_skills::mcp::DeliveryFamily;
use gobby_skills::parser::ParsedSkill;
use gobby_skills::registry::Registry;
use gobby_skills::scanner::Scanner;
use serde_json::{Value, json};
use tower_service::Service;
use uuid::Uuid;

const SERVER: &str = "gobby-skills";
const INSTALL_TOOL: &str = "install_skill";
const IMPORT: &str = "/api/skills/import";
const HUB_INSTALL: &str = "/api/skills/hubs/install";
const PROJECT: Uuid = Uuid::from_u128(33);
const SKILL: Uuid = Uuid::from_u128(65);
const COMPANION: &str = "references/notes.md";

type AcquisitionTrace = Arc<Mutex<Vec<(InstallSource, Option<Uuid>)>>>;

fn fixture() -> (Arc<InstallFixture>, AcquisitionTrace) {
    let trace = AcquisitionTrace::default();
    let acquired = Arc::clone(&trace);
    let install = InstallFixture::new(
        Scanner::embedded(),
        move |source, project| {
            let (origin, source_path, source_ref) = match &source {
                InstallSource::Import(path) => (InstallOrigin::Local, path.clone(), None),
                InstallSource::Hub {
                    hub_name,
                    slug,
                    version,
                } => (
                    InstallOrigin::Hub,
                    format!("hub:{hub_name}/{slug}"),
                    version.clone(),
                ),
            };
            acquired
                .lock()
                .expect("acquisition trace")
                .push((source, project));
            let item = InstallSnapshot {
                skill: ParsedSkill {
                    name: "field-notes".into(),
                    description: "Collect field notes".into(),
                    body: "Record the date and location.".into(),
                    ..ParsedSkill::default()
                },
                files: BTreeMap::from([(COMPANION.into(), b"Field notes template".to_vec())]),
                origin,
                source_path,
                source_ref,
            };
            async move { Ok(vec![item]) }
        },
        |snapshot, project| async move {
            let record = json!({
                "id": SKILL,
                "name": snapshot.skill.name,
                "project_id": project,
                "source_path": snapshot.source_path,
                "source_ref": snapshot.source_ref,
                "files": snapshot.files.keys().collect::<Vec<_>>(),
            });
            Ok(InstallReceipt { id: SKILL, record })
        },
    );
    (Arc::new(install), trace)
}

fn request(path: &str, body: Value) -> Result<Request<Body>> {
    Ok(Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/json")
        .extension(Admission::Admitted(Caller::ApiKey {
            user_id: "fixture-user".into(),
            machine_id: "fixture-machine".into(),
            key_id: "fixture-key".into(),
        }))
        .body(Body::from(serde_json::to_vec(&body)?))?)
}

fn claims(family: &SkillsFamily, path: &str) -> Result<bool> {
    let (parts, _) = request(path, Value::Null)?.into_parts();
    Ok(<SkillsFamily as RouteFamily<()>>::claims(family, &parts))
}

async fn post(family: &SkillsFamily, path: &str, body: Value) -> Result<(StatusCode, Value)> {
    let mut router: Router = family.router();
    let (parts, body) = router.call(request(path, body)?).await?.into_parts();
    Ok((
        parts.status,
        serde_json::from_slice(&to_bytes(body, 64 * 1024).await?)?,
    ))
}

fn mcp(install: Option<Arc<InstallFixture>>) -> Result<ToolRegistry> {
    // The delivery registrar needs a lazy pool. This fixture never acquires a connection.
    let pool = Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-skills-install-fixture".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    let family = DeliveryFamily::new(Arc::new(Registry::new(pool, |_| {})));
    let family = match install {
        Some(install) => family.with_install_fixture(install),
        None => family,
    };
    Ok(ToolRegistry::new(vec![Box::new(family)])?)
}

fn caller() -> ToolContext {
    ToolContext {
        project_id: Some(Uuid::from_u128(99).to_string()),
        caller: Some(ToolCaller::Session {
            session_id: "fixture-session".into(),
            user_id: Some("fixture-user".into()),
            project_id: PROJECT.to_string(),
        }),
        ..ToolContext::default()
    }
}

#[tokio::test]
async fn unbound_install_and_import_stay_proxy() -> Result<()> {
    let registry = mcp(None)?;
    assert_eq!(
        <SkillsFamily as RouteFamily<()>>::default_backend(&SKILLS),
        RouteBackend::Proxy
    );
    assert!(!claims(&SKILLS, IMPORT)?);
    assert!(!claims(&SKILLS, HUB_INSTALL)?);
    assert_eq!(
        BackendTable::compiled_default(&registry).backend(SERVER, INSTALL_TOOL),
        Backend::Proxy
    );
    assert!(matches!(
        registry
            .call(
                SERVER,
                INSTALL_TOOL,
                caller(),
                json!({"source":"field-notes"})
            )
            .await,
        Err(ToolError::UnknownTool { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn bound_http_import_projects_skill_and_companion() -> Result<()> {
    let (install, acquired) = fixture();
    let family = SkillsFamily::default().with_install_fixture(install);
    assert!(claims(&family, IMPORT)?);
    let (status, result) = post(
        &family,
        IMPORT,
        json!({"source":" field-notes ","project_id":PROJECT}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        json!({"imported":1,"skills":[{
        "id":SKILL,"name":"field-notes","project_id":PROJECT,"source_path":"field-notes",
        "source_ref":null,"files":[COMPANION]
    }],"errors":[]})
    );
    assert_eq!(
        *acquired.lock().expect("acquisition trace"),
        [(InstallSource::Import("field-notes".into()), Some(PROJECT))]
    );
    Ok(())
}

#[tokio::test]
async fn bound_http_hub_install_projects_requested_provenance() -> Result<()> {
    let (install, acquired) = fixture();
    let family = SkillsFamily::default().with_install_fixture(install);
    assert!(claims(&family, HUB_INSTALL)?);
    let (status, result) = post(
        &family,
        HUB_INSTALL,
        json!({"hub_name":"fixture-hub","slug":"field-notes","version":"v1"}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        result,
        json!({"installed":true,"skill":{
            "id":SKILL,"name":"field-notes","project_id":null,"source_path":"hub:fixture-hub/field-notes",
            "source_ref":"v1","files":[COMPANION]
        }})
    );
    assert_eq!(
        *acquired.lock().expect("acquisition trace"),
        [(
            InstallSource::Hub {
                hub_name: "fixture-hub".into(),
                slug: "field-notes".into(),
                version: Some("v1".into())
            },
            None
        )]
    );
    Ok(())
}

#[tokio::test]
async fn bound_mcp_install_matches_descriptor_and_project_scope() -> Result<()> {
    let (install, acquired) = fixture();
    let registry = mcp(Some(install))?;
    let tool = registry
        .tool(SERVER, INSTALL_TOOL)
        .expect("bound install descriptor");
    assert!(!tool.read_only());
    assert_eq!(
        tool.description(),
        "Install a skill from a local path, GitHub URL, or ZIP archive. Auto-detects source type."
    );
    assert_eq!(tool.input_schema()["required"], json!([]));
    assert_eq!(
        tool.input_schema()["properties"]["project_scoped"]["default"],
        false
    );
    assert_eq!(
        BackendTable::compiled_default(&registry).backend(SERVER, INSTALL_TOOL),
        Backend::Proxy
    );
    assert_eq!(
        registry
            .call(
                SERVER,
                INSTALL_TOOL,
                caller(),
                json!({"source":" field-notes ","project_scoped":true})
            )
            .await?,
        json!({"success":true,"installed":true,"skill_id":SKILL,"skill_name":"field-notes","source_type":"local"})
    );
    assert_eq!(
        *acquired.lock().expect("acquisition trace"),
        [(InstallSource::Import("field-notes".into()), Some(PROJECT))]
    );
    Ok(())
}

fn guarded_fixture(
    scanner: Scanner,
    acquire: impl Fn() -> Result<Vec<InstallSnapshot>, DomainError> + Send + Sync + 'static,
) -> (Arc<InstallFixture>, Arc<AtomicUsize>) {
    let publishes = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&publishes);
    let install = InstallFixture::new(
        scanner,
        move |_, _| std::future::ready(acquire()),
        move |_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            std::future::ready(Ok(InstallReceipt {
                id: SKILL,
                record: Value::Null,
            }))
        },
    );
    (Arc::new(install), publishes)
}

#[tokio::test]
async fn bound_install_blocks_rejected_companions_before_publish() -> Result<()> {
    const RULE: &str =
        r#"[{"id":"fixture-marker","severity":"HIGH","pattern":"FIXTURE_REVIEW_MARKER"}]"#;
    for (rules, path, status, message) in [
        (
            RULE,
            COMPANION,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Skill failed security scan",
        ),
        (
            "[]",
            COMPANION,
            StatusCode::SERVICE_UNAVAILABLE,
            "Security scanner unavailable",
        ),
        (
            RULE,
            "references//notes.md",
            StatusCode::SERVICE_UNAVAILABLE,
            "Security scanner unavailable",
        ),
    ] {
        let (install, publishes) = guarded_fixture(Scanner::from_rules_json(rules), move || {
            Ok(vec![InstallSnapshot {
                skill: ParsedSkill {
                    name: "field-notes".into(),
                    body: "Record the location.".into(),
                    ..ParsedSkill::default()
                },
                files: BTreeMap::from([(path.into(), b"FIXTURE_REVIEW_MARKER".to_vec())]),
                origin: InstallOrigin::Hub,
                source_path: "fixture-hub/field-notes".into(),
                source_ref: None,
            }])
        });
        let family = SkillsFamily::default().with_install_fixture(Arc::clone(&install));
        assert_eq!(
            post(
                &family,
                HUB_INSTALL,
                json!({"hub_name":"fixture-hub","slug":"field-notes"})
            )
            .await?,
            (status, json!({"detail":message}))
        );
        let registry = mcp(Some(install))?;
        assert_eq!(
            registry
                .call(
                    SERVER,
                    INSTALL_TOOL,
                    caller(),
                    json!({"source":"fixture-hub:field-notes"})
                )
                .await?,
            json!({"success":false,"error":message})
        );
        assert_eq!(publishes.load(Ordering::Relaxed), 0);
    }
    Ok(())
}

#[tokio::test]
async fn bound_install_checks_admission_before_acquisition() -> Result<()> {
    let acquired = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&acquired);
    let (install, publishes) = guarded_fixture(Scanner::embedded(), move || {
        count.fetch_add(1, Ordering::Relaxed);
        Ok(Vec::new())
    });
    let family = SkillsFamily::default().with_install_fixture(Arc::clone(&install));
    let mut router: Router = family.router();
    for (admission, status) in [
        (Admission::Unauthenticated, StatusCode::UNAUTHORIZED),
        (
            Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: "fixture-user".into(),
                project_id: PROJECT.to_string(),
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
                project_id: PROJECT.to_string(),
                machine_id: "fixture-machine".into(),
                agent_run_id: None,
                managed_execution_id: None,
                exp: i64::MAX,
                iat: 0,
            })),
            StatusCode::FORBIDDEN,
        ),
    ] {
        for (path, body) in [
            (IMPORT, json!({"source":"field-notes","project_id":PROJECT})),
            (
                HUB_INSTALL,
                json!({"hub_name":"fixture-hub","slug":"field-notes","project_id":PROJECT}),
            ),
        ] {
            let mut request = request(path, body)?;
            request.extensions_mut().insert(admission.clone());
            assert_eq!(router.call(request).await?.status(), status);
        }
    }
    let registry = mcp(Some(install))?;
    assert!(
        matches!(registry.call(SERVER, INSTALL_TOOL, ToolContext::default(), json!({"source":"field-notes"})).await,
        Err(ToolError::Failed { code, .. }) if code == "CALLER_REQUIRED")
    );
    let key = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: "fixture-user".into(),
        }),
        project_id: Some(PROJECT.to_string()),
        ..ToolContext::default()
    };
    let result = registry
        .call(
            SERVER,
            INSTALL_TOOL,
            key,
            json!({"source":"field-notes","project_scoped":true}),
        )
        .await?;
    assert_eq!(result["success"], false);
    assert_eq!(acquired.load(Ordering::Relaxed), 0);
    assert_eq!(publishes.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn bound_hub_install_projects_safe_acquisition_errors() -> Result<()> {
    let (install, publishes) = guarded_fixture(Scanner::embedded(), || {
        Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "fixture provider diagnostic",
        ))
    });
    let family = SkillsFamily::default().with_install_fixture(Arc::clone(&install));
    assert_eq!(
        post(
            &family,
            HUB_INSTALL,
            json!({"hub_name":"fixture-hub","slug":"field-notes"})
        )
        .await?,
        (
            StatusCode::BAD_GATEWAY,
            json!({"detail":"Download failed: skill source unavailable"})
        )
    );
    let registry = mcp(Some(install))?;
    assert_eq!(
        registry
            .call(
                SERVER,
                INSTALL_TOOL,
                caller(),
                json!({"source":"fixture-hub:field-notes"})
            )
            .await?,
        json!({"success":false,"error":"Skill source unavailable"})
    );
    assert_eq!(publishes.load(Ordering::Relaxed), 0);
    Ok(())
}
