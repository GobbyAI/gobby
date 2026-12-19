//! Native replay of the Skills HTTP recordings selected for this tranche.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::ensure;
use axum::body::{Bytes, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE};
use gobby_core::admission::AgentClaims;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::SchemaRunner;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_skills::family::SkillsFamily;
use gobby_skills::model::RegistryEvent;
use gobby_skills::registry::Registry;
use gobby_skills::scanner::Scanner;
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

const CASES: &[&str] = &[
    "http_list_default",
    "http_list_filter_project",
    "http_list_filter_enabled",
    "http_list_include_deleted",
    "http_list_bad_limit",
    "http_search_keyword",
    "http_search_missing_query",
    "http_search_bad_mode",
    "http_stats_counts",
    "http_stats_project",
    "http_get_ok",
    "http_get_unknown",
    "http_get_browser_scope",
    "http_export_ok",
    "http_export_unknown",
    "http_export_browser_scope",
    "http_files_list_ok",
    "http_files_list_unknown",
    "http_files_list_browser_scope",
    "http_file_read_ok",
    "http_file_read_nested_ok",
    "http_file_read_binary",
    "http_file_read_missing",
    "http_file_read_browser_scope_case",
    "http_create_ok",
    "http_create_duplicate_name",
    "http_create_invalid_frontmatter",
    "http_create_missing_field",
    "http_update_content",
    "http_update_omitted_fields",
    "http_update_explicit_null",
    "http_update_empty_object",
    "http_update_invalid",
    "http_update_unknown",
    "http_delete_ok",
    "http_delete_unknown",
    "http_move_to_project_ok",
    "http_move_to_project_collision",
    "http_move_to_installed_ok",
    "http_move_to_installed_collision",
    "http_restore_ok",
    "http_restore_live_slot_conflict",
    "http_file_write_ok",
    "http_file_write_nested_ok",
    "http_file_write_over_limit",
    "scanner_clean",
    "scanner_injection_hit",
    "scanner_injection_near",
    "scanner_execution_hit",
    "scanner_execution_near",
    "scanner_exfil_hit",
    "scanner_exfil_near",
    "scanner_post_hit",
    "scanner_privilege_hit",
    "scanner_privilege_near",
    "scanner_postgres_guard",
    "http_list_browser_scope",
    "http_search_browser_scope",
    "http_stats_browser_scope",
    "http_create_browser",
    "http_update_browser",
    "http_delete_browser",
    "http_move_to_project_browser_case",
    "http_move_to_installed_browser",
    "http_restore_browser",
    "http_file_write_browser",
    "http_scan_browser",
    "http_list_preflight",
    "http_create_preflight",
    "http_files_list_preflight",
    "http_list_none",
    "http_search_none",
    "http_stats_none",
    "http_get_none",
    "http_export_none",
    "http_files_list_none",
    "http_file_read_none",
    "http_create_none",
    "http_update_none",
    "http_delete_none",
    "http_move_to_project_none",
    "http_move_to_installed_none",
    "http_restore_none",
    "http_file_write_none",
    "http_scan_none",
    "http_create_cookie_revoked",
    "http_restore_defaults_ok",
    "http_restore_defaults_browser",
    "http_restore_defaults_none",
];

const DEFAULTS: &[(&str, &[u8])] = &[(
    "skills/synthetic-default/SKILL.md",
    b"---\nname: synthetic-default\ndescription: Synthetic default\n---\n\nBody.\n",
)];

struct LiveBrowser(AgentClaims);

impl CapabilityLiveness for LiveBrowser {
    fn is_live<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async move {
            claims.session_id == self.0.session_id
                && claims.agent_run_id == self.0.agent_run_id
                && claims.project_id == self.0.project_id
        })
    }
}

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

fn load_case(name: &str) -> Result<Value> {
    let path = corpus().join(format!("catalog_skills_{name}.json"));
    serde_json::from_str(&fs::read_to_string(&path)?).with_context(|| path.display().to_string())
}

fn project(case: &Value) -> Result<Option<Uuid>> {
    case["request"]["headers"]["X-Gobby-Project-Id"]
        .as_str()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(Into::into)
}

fn prepare(db: &mut postgres::Client, case: &Value) -> Result<()> {
    db.execute("DELETE FROM skills", &[])?;
    let request_project = case["request"]["query"]["project_id"]
        .as_str()
        .map(Uuid::parse_str)
        .transpose()?;
    // Peer IDs referenced by the project-scoped SQL recordings.
    let peer = match case["name"].as_str() {
        Some("catalog_skills_http_list_browser_scope") => {
            Some("58543551-feab-5553-892f-624f0db2bf93")
        }
        Some("catalog_skills_http_search_browser_scope") => {
            Some("491e32ae-8afc-5d77-997e-81a26d78c833")
        }
        Some("catalog_skills_http_stats_browser_scope") => {
            Some("2b1251ad-dd01-532d-bad6-147b0dabc4f5")
        }
        Some("catalog_skills_http_get_browser_scope") => {
            Some("3c398cf4-adf8-551e-a3e7-b096e94345ec")
        }
        Some("catalog_skills_http_export_browser_scope") => {
            Some("87e1ccd8-e2ed-57bd-9268-e16f3590d2fa")
        }
        Some("catalog_skills_http_files_list_browser_scope") => {
            Some("53916efd-21a6-5ee5-99d4-8b7a1383e379")
        }
        Some("catalog_skills_http_file_read_browser_scope_case") => {
            Some("834cfa99-07cf-5414-87f8-9848c6d40375")
        }
        _ => None,
    }
    .map(Uuid::parse_str)
    .transpose()?;
    for id in [project(case)?, request_project, peer]
        .into_iter()
        .flatten()
    {
        db.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
            &[&id, &id.to_string()],
        )?;
    }
    for seed in case["seed"].as_array().into_iter().flatten() {
        if let Some(file) = seed["sql"].as_str() {
            ensure!(
                Path::new(file).file_name().and_then(|name| name.to_str()) == Some(file),
                "expected an in-corpus Skills SQL seed"
            );
            db.batch_execute(&fs::read_to_string(corpus().join("seeds").join(file))?)?;
        }
    }
    Ok(())
}

fn expand_large(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let Some(size) = text
                .strip_prefix("@large_body:")
                .and_then(|token| token.strip_suffix('@'))
                .and_then(|size| size.parse::<usize>().ok())
            {
                let unit = "synthetic large body text. ";
                *text = unit.repeat(size.div_ceil(unit.len()));
                text.truncate(size);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(expand_large),
        Value::Object(values) => values.values_mut().for_each(expand_large),
        _ => {}
    }
}

fn normalize_response(observed: &mut Value, expected: &Value) {
    if let Some(token) = expected.as_str() {
        if token.starts_with("@ts:") && token.ends_with('@') {
            assert!(
                observed
                    .as_str()
                    .is_some_and(|value| value.contains('T') && value.ends_with("+00:00")),
                "expected UTC timestamp, got {observed}"
            );
            *observed = expected.clone();
        } else if token == "@mask@" {
            assert!(
                observed
                    .as_f64()
                    .is_some_and(|value| value.is_finite() && value >= 0.0)
                    || observed.as_array().is_some_and(Vec::is_empty),
                "expected a count or an empty list, got {observed}"
            );
            *observed = expected.clone();
        }
    } else if let (Some(observed), Some(expected)) = (observed.as_array_mut(), expected.as_array())
    {
        for (actual, oracle) in observed.iter_mut().zip(expected) {
            normalize_response(actual, oracle);
        }
    } else if let (Some(observed), Some(expected)) =
        (observed.as_object_mut(), expected.as_object())
    {
        for (name, oracle) in expected {
            if let Some(actual) = observed.get_mut(name) {
                normalize_response(actual, oracle);
            }
        }
    }
}

pub(super) fn snapshot(db: &mut postgres::Client) -> Result<String> {
    let row = db.query_one(
        "SELECT jsonb_build_array(
        (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.id) FROM skills s),
        (SELECT jsonb_agg(to_jsonb(f) ORDER BY f.id) FROM skill_files f))::text",
        &[],
    )?;
    Ok(row.get(0))
}

fn make_request(case: &Value) -> Result<Request<Body>> {
    let request = &case["request"];
    let path = request["path"].as_str().context("case has an HTTP path")?;
    let mut parameters = Vec::new();
    for (key, value) in request["query"].as_object().into_iter().flatten() {
        let value = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        ensure!(
            value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte)),
            "unexpected query value needing encoding: {value}"
        );
        parameters.push(format!("{key}={value}"));
    }
    let uri = if parameters.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", parameters.join("&"))
    };
    let key = gobby_core::api_key_format::encode(&[7; 32]);
    let mut payload = request["body"].clone();
    expand_large(&mut payload);
    let body = if payload.is_null() {
        Body::empty()
    } else {
        Body::from(payload.to_string())
    };
    let mut builder = Request::builder()
        .method(
            request["method"]
                .as_str()
                .context("case has an HTTP method")?,
        )
        .uri(uri)
        .header("host", "127.0.0.1")
        .header("content-type", "application/json");
    if request["method"] == "OPTIONS" {
        for name in ["Origin", "Access-Control-Request-Method"] {
            builder = builder.header(
                name,
                request["headers"][name]
                    .as_str()
                    .context("preflight header")?,
            );
        }
    } else if case["credential"] != "none" {
        builder = builder.header(AUTHORIZATION, format!("Bearer {key}"));
    }
    Ok(builder.body(body)?)
}

async fn receive(
    case: &Value,
    registry: Arc<Registry>,
    scanner: Arc<Scanner>,
    replacement_body: Option<Body>,
) -> Result<(StatusCode, Value)> {
    let mut request = make_request(case)?;
    if let Some(body) = replacement_body {
        *request.body_mut() = body;
    }
    let revoked = case["name"] == "catalog_skills_http_create_cookie_revoked";
    let browser = case["credential"] == "browser:caller" || revoked;
    let family = Box::leak(Box::new(
        SkillsFamily::with_http_services(registry.clone(), scanner).with_bundled_assets(
            registry,
            DEFAULTS.to_vec(),
            || None,
        ),
    ));
    let auth = Arc::new(AuthState::new(
        "fixture-machine-credential".into(),
        Some(Arc::new(FixtureKey)),
        Default::default(),
    )?);
    let backend = "127.0.0.1:1".parse()?;
    let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
    if browser {
        let cookies = Arc::new(BrowserTestingRegistry::new());
        let claims = AgentClaims {
            kind: "agent_run".into(),
            session_id: "skills-http-session".into(),
            project_id: project(case)?
                .context("browser case has a caller project")?
                .to_string(),
            machine_id: "fixture-machine".into(),
            agent_run_id: Some("skills-http-run".into()),
            managed_execution_id: None,
            iat: 1_700_000_000,
            exp: 1_700_003_600,
        };
        let token = cookies.mint("fixture-user", &claims);
        if revoked {
            cookies.revoke(&token);
        }
        let headers = request.headers_mut();
        headers.remove(AUTHORIZATION);
        headers.insert(COOKIE, format!("gobby_session={token}").parse()?);
        headers.insert("x-gobby-project-id", claims.project_id.parse()?);
        state = state.with_browser_testing(
            BrowserTestingOwner::Native,
            cookies,
            Arc::new(LiveBrowser(claims)),
        );
    }
    let overrides = BTreeMap::from([("skills".into(), RouteBackend::Native)]);
    let door = FrontDoor::new(
        state.clone(),
        RouteTable::new(&[family], &overrides, &state),
    );
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        door.handle(request, backend, false),
    )
    .await?;
    let status = response.status();
    let oracle_headers = case["response"]["headers"]
        .as_object()
        .context("recorded headers")?;
    for (name, expected) in oracle_headers {
        assert_eq!(
            response
                .headers()
                .get(name)
                .and_then(|header| header.to_str().ok()),
            expected.as_str(),
            "header {name} for {}",
            case["name"],
        );
    }
    let json = response
        .headers()
        .get(CONTENT_TYPE)
        .is_some_and(|value| value == "application/json");
    let body = to_bytes(response.into_body(), 2 * 1024 * 1024).await?;
    let payload = if json {
        serde_json::from_slice(&body)
            .with_context(|| format!("expected JSON from native Skills with status {status}"))?
    } else {
        Value::String(String::from_utf8(body.to_vec())?)
    };
    Ok((status, payload))
}

fn expected_event(
    case: &Value,
    status: StatusCode,
    result: &Value,
) -> Result<Option<RegistryEvent>> {
    if !status.is_success() {
        return Ok(None);
    }
    let request = &case["request"];
    let path = request["path"].as_str().context("case has an HTTP path")?;
    let id = || {
        path.split('/')
            .nth(3)
            .context("mutation has a path ID")
            .and_then(|id| Uuid::parse_str(id).map_err(Into::into))
    };
    Ok(match request["method"].as_str() {
        Some("POST") if path == "/api/skills" => Some(RegistryEvent::Created {
            skill_id: Uuid::parse_str(result["id"].as_str().context("created skill ID")?)?,
        }),
        Some("POST") if path == "/api/skills/restore-defaults" => Some(RegistryEvent::BulkChanged),
        Some("DELETE") => Some(RegistryEvent::Deleted { skill_id: id()? }),
        Some("PUT" | "POST") if path != "/api/skills/scan" => {
            Some(RegistryEvent::Updated { skill_id: id()? })
        }
        _ => None,
    })
}

#[test]
fn skills_http_replay_selected_recordings() -> Result<()> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(()),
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed_events = events.clone();
    let registry = runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-skills-http-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok::<_, anyhow::Error>(Arc::new(Registry::new(pool, move |event| {
            observed_events
                .lock()
                .expect("test events lock")
                .push(event);
        })))
    })?;
    let scanner = Arc::new(Scanner::embedded());
    for name in CASES {
        let case = load_case(name)?;
        prepare(&mut db, &case).with_context(|| format!("seeding {name}"))?;
        let before = snapshot(&mut db)?;
        events.lock().expect("test events lock").clear();
        let (status, mut body) = runtime
            .block_on(receive(&case, registry.clone(), scanner.clone(), None))
            .with_context(|| format!("replaying {name}"))?;
        let mut expected = case["response"]["body"].clone();
        if *name == "http_restore_live_slot_conflict" {
            // Approved D84 difference 8a05b549. The existing 500 shape loses driver diagnostics.
            assert!(
                expected["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("idx_skills_name_project_source"))
            );
            expected = json!({"detail": "A live skill already occupies this name and scope."});
        }
        let cleared: Option<&[&str]> = match *name {
            "http_update_omitted_fields" | "http_update_content" | "http_update_empty_object" => {
                Some(&[])
            }
            "http_update_explicit_null" => Some(&["version", "license", "metadata"]),
            _ => None,
        };
        if let Some(cleared) = cleared {
            // Named difference ba1e0c20. Python's route nulls every omitted nullable field;
            // the native route keeps its seeded column and clears only an explicit null.
            let seeded = json!({
                "version": "2.0.0",
                "license": "MIT",
                "compatibility": "synthetic",
                "allowed_tools": ["Read"],
                "metadata": {"category": "synthetic"},
            });
            for (field, seed) in seeded.as_object().context("seeded columns")? {
                assert!(expected[field].is_null(), "{name}: Python nulls {field}");
                if !cleared.contains(&field.as_str()) {
                    expected[field] = seed.clone();
                }
            }
        }
        expand_large(&mut expected);
        normalize_response(&mut body, &expected);
        assert_eq!(
            Some(u64::from(status.as_u16())),
            case["response"]["status"].as_u64(),
            "status for {name}: {body}"
        );
        assert_eq!(body, expected, "body for {name}");
        let event = expected_event(&case, status, &body)?;
        assert_eq!(
            &*events.lock().expect("test events lock"),
            event.as_slice(),
            "events for {name}"
        );
        match event {
            None => assert_eq!(
                snapshot(&mut db)?,
                before,
                "unexpected registry effects for {name}"
            ),
            Some(ref event) => verify_write(&mut db, name, event, &body)?,
        }
        if *name == "http_export_ok" {
            let id = Uuid::parse_str(body["skill_id"].as_str().context("exported skill ID")?)?;
            let metadata = json!({"date": "2026-01-01", "opt_in": "yes", "rate": 1e-8}).to_string();
            db.execute(
                "UPDATE skills SET version = 'on', metadata = $2::text::jsonb WHERE id = $1",
                &[&id, &metadata],
            )?;
            let before = snapshot(&mut db)?;
            let (status, payload) =
                runtime.block_on(receive(&case, registry.clone(), scanner.clone(), None))?;
            assert_eq!(status, StatusCode::OK);
            let content = payload["content"].as_str().context("export content")?;
            assert!(content.contains("\nversion: 'on'\n"), "{content}");
            assert!(content.contains("\n  date: '2026-01-01'\n"), "{content}");
            assert!(content.contains("\n  opt_in: 'yes'\n"), "{content}");
            assert!(content.contains("\n  rate: 1.0e-8\n"), "{content}");
            assert_eq!(snapshot(&mut db)?, before);
            assert!(events.lock().expect("test events lock").is_empty());
        }
        if *name == "http_files_list_ok" {
            let mut filtered = case.clone();
            filtered["request"]["query"]["path_prefix"] = json!("guide.");
            let (status, payload) =
                runtime.block_on(receive(&filtered, registry.clone(), scanner.clone(), None))?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(payload, json!({"files": [expected["files"][0]]}));
            assert_eq!(snapshot(&mut db)?, before);
            assert!(events.lock().expect("test events lock").is_empty());
        }
        if *name == "http_delete_ok" {
            let mut deleted = case.clone();
            deleted["request"]["method"] = json!("GET");
            let id = body["id"].as_str().context("deleted skill ID")?;
            let after_delete = snapshot(&mut db)?;
            for suffix in ["", "/export", "/files", "/files/guide.md"] {
                deleted["request"]["path"] = json!(format!("/api/skills/{id}{suffix}"));
                let (status, payload) =
                    runtime.block_on(receive(&deleted, registry.clone(), scanner.clone(), None))?;
                assert_eq!(status, StatusCode::NOT_FOUND, "deleted read {suffix}");
                let detail = if suffix == "/files/guide.md" {
                    "Skill file not found: guide.md".to_owned()
                } else {
                    format!("Skill {id} not found")
                };
                assert_eq!(payload, json!({"detail": detail}));
            }
            assert_eq!(snapshot(&mut db)?, after_delete);
            let (status, purged) =
                runtime.block_on(receive(&case, registry.clone(), scanner.clone(), None))?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                purged,
                json!({"deleted": true, "purged": true, "id": body["id"]})
            );
            let id = Uuid::parse_str(body["id"].as_str().context("deleted skill ID")?)?;
            assert_eq!(
                &*events.lock().expect("test events lock"),
                &[
                    RegistryEvent::Deleted { skill_id: id },
                    RegistryEvent::Deleted { skill_id: id },
                ]
            );
            assert!(
                db.query_opt("SELECT id FROM skills WHERE id = $1", &[&id])?
                    .is_none()
            );
            assert!(
                db.query_opt(
                    "SELECT 1 FROM skill_files WHERE skill_id = $1 LIMIT 1",
                    &[&id]
                )?
                .is_none()
            );
        }
    }
    verify_body_ceiling(&runtime, &mut db, &registry, &scanner, &events)?;
    let scan = load_case("scanner_clean")?;
    let unavailable = Arc::new(Scanner::from_rules_json("{"));
    let (status, body) = runtime.block_on(receive(&scan, registry.clone(), unavailable, None))?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, json!({"detail": "Security scanner unavailable"}));
    drop(db);
    run.teardown()?;
    Ok(())
}

fn verify_write(
    db: &mut postgres::Client,
    name: &str,
    event: &RegistryEvent,
    body: &Value,
) -> Result<()> {
    let id = match event {
        RegistryEvent::Created { skill_id }
        | RegistryEvent::Updated { skill_id }
        | RegistryEvent::Deleted { skill_id } => skill_id,
        RegistryEvent::BulkChanged => {
            let row = db.query_one(
                "SELECT array_agg(name) FROM skills WHERE deleted_at IS NULL",
                &[],
            )?;
            assert_eq!(
                row.try_get::<_, Vec<String>>(0)?,
                ["synthetic-default"],
                "{name}"
            );
            return Ok(());
        }
    };
    if let Some(path) = body["path"].as_str() {
        let row = db.query_one(
            "SELECT content, content_hash, size_bytes::bigint FROM skill_files
              WHERE skill_id = $1 AND path = $2 AND deleted_at IS NULL",
            &[id, &path],
        )?;
        assert_eq!(
            row.try_get::<_, &str>(0)
                .with_context(|| format!("{name}: stored file content"))?,
            body["content"].as_str().context("file content")?,
            "{name}"
        );
        assert_eq!(
            row.try_get::<_, &str>(1)
                .with_context(|| format!("{name}: stored file hash"))?,
            body["content_hash"].as_str().context("file hash")?,
            "{name}"
        );
        assert_eq!(
            row.try_get::<_, i64>(2)
                .with_context(|| format!("{name}: stored file size"))?,
            body["size_bytes"].as_i64().context("file size")?,
            "{name}"
        );
        return Ok(());
    }
    let row = db.query_one(
        "SELECT to_jsonb(s)::text FROM skills s WHERE id = $1",
        &[id],
    )?;
    let stored: Value = serde_json::from_str(row.get::<_, &str>(0))?;
    if matches!(event, RegistryEvent::Deleted { .. }) {
        assert!(stored["deleted_at"].is_string(), "{name}");
    } else {
        let skill = body.get("skill").unwrap_or(body);
        for field in [
            "id",
            "name",
            "description",
            "content",
            "version",
            "license",
            "compatibility",
            "allowed_tools",
            "metadata",
            "project_id",
            "source",
            "source_type",
            "enabled",
            "always_apply",
            "injection_format",
            "deleted_at",
        ] {
            assert_eq!(stored[field], skill[field], "{name}: stored {field}");
        }
    }
    Ok(())
}

fn verify_body_ceiling(
    runtime: &tokio::runtime::Runtime,
    db: &mut postgres::Client,
    registry: &Arc<Registry>,
    scanner: &Arc<Scanner>,
    events: &Mutex<Vec<RegistryEvent>>,
) -> Result<()> {
    for name in [
        "http_create_ok",
        "http_update_content",
        "http_file_write_ok",
        "scanner_clean",
    ] {
        let case = load_case(name)?;
        prepare(db, &case)?;
        let before = snapshot(db)?;
        events.lock().expect("test events lock").clear();

        // D84 a9e07a9e. Reuse a single chunk so the test does not allocate a giant input.
        let chunk = Bytes::from(vec![b' '; 1024 * 1024]);
        let chunks = futures_util::stream::iter(
            (0..64)
                .map(move |_| Ok::<_, std::io::Error>(chunk.clone()))
                .chain([Ok(Bytes::from_static(b" "))]),
        );
        let (status, body) = runtime.block_on(receive(
            &case,
            registry.clone(),
            scanner.clone(),
            Some(Body::from_stream(chunks)),
        ))?;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{name}");
        assert_eq!(
            body,
            json!({"detail": "Skill request body is too large"}),
            "{name}"
        );
        assert_eq!(snapshot(db)?, before, "{name}");
        assert!(
            events.lock().expect("test events lock").is_empty(),
            "{name}"
        );
    }
    Ok(())
}
