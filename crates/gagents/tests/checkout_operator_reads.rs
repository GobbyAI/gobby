use std::{sync::Arc, time::Duration};

use anyhow::Result;
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use gobby_agents::{CheckoutsFamily, checkout_reads::worktree_branch_owner};
use gobby_core::{
    admission::{Admission, AgentClaims, Caller},
    family::{ConfigEpoch, ContextParts, FamilyContext, config_channel},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::{Credential, PathMatch, PeerRule, RouteFamily},
    schema::{SchemaRunner, schema_identity},
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

const ROUTE: &str = "/api/source-control/worktrees/operator";
const CLAIM_SESSION: &str = "/api/source-control/worktrees/operator/claim-session";
const WEB: &str = "/api/source-control/worktrees";
const USER: Uuid = uuid!("10000000-0000-4000-8000-000000000001");
const OTHER_USER: Uuid = uuid!("10000000-0000-4000-8000-000000000002");
const LOCAL: Uuid = uuid!("10000000-0000-4000-8000-000000000003");
const REMOTE: Uuid = uuid!("10000000-0000-4000-8000-000000000004");
const PRIVATE: Uuid = uuid!("10000000-0000-4000-8000-000000000005");
const PROJECT: Uuid = uuid!("10000000-0000-4000-8000-000000000006");
const OTHER_PROJECT: Uuid = uuid!("10000000-0000-4000-8000-000000000007");
const OLDEST: Uuid = uuid!("10000000-0000-4000-8000-000000000008");
const REMOTE_ROW: Uuid = uuid!("10000000-0000-4000-8000-000000000009");
const PRIVATE_ROW: Uuid = uuid!("10000000-0000-4000-8000-000000000010");
const MISSING: Uuid = uuid!("10000000-0000-4000-8000-000000000011");

struct Fixture {
    family: CheckoutsFamily,
    _home: tempfile::TempDir,
    database: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut db = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut db, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("machine_id"), LOCAL.to_string())?;
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-checkout-operator-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::new(pool)),
            config,
            home: home.path().to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Default::default(),
        });
        let family = CheckoutsFamily::new();
        <CheckoutsFamily as RouteFamily<()>>::start(&family, &context)
            .await
            .expect("checkouts family starts");
        Ok(Self {
            family,
            _home: home,
            database,
        })
    }

    async fn seed(&self) -> Result<()> {
        let (client, driver) =
            tokio_postgres::connect(self.database.url(), tokio_postgres::NoTls).await?;
        let driver = tokio::spawn(driver);
        client
            .batch_execute(&format!(
                "INSERT INTO users (id,email,name,password_hash) VALUES
                   ('{USER}','owner@example.test','Owner','fixture'),
                   ('{OTHER_USER}','other@example.test','Other','fixture');
                 INSERT INTO machines (id,owner_user_id) VALUES
                   ('{LOCAL}','{USER}'), ('{REMOTE}','{USER}'), ('{PRIVATE}','{OTHER_USER}');
                 INSERT INTO projects (id,name) VALUES ('{PROJECT}','home'), ('{OTHER_PROJECT}','other');
                 INSERT INTO worktrees (id,project_id,machine_id,branch_name,worktree_path,status,created_at) VALUES
                   ('{OLDEST}','{OTHER_PROJECT}','{LOCAL}','old','/adopted/old','stale','2026-01-01'),
                   ('{REMOTE_ROW}','{PROJECT}','{REMOTE}','remote','/fixture/remote','active','2026-01-02'),
                   ('{PRIVATE_ROW}','{PROJECT}','{PRIVATE}','private','/fixture/private','active','2026-01-02');
                 INSERT INTO worktrees (id,project_id,machine_id,branch_name,worktree_path,status,created_at)
                   SELECT ('20000000-0000-4000-8000-' || lpad(i::text, 12, '0'))::uuid,
                     CASE WHEN i = 50 THEN '{OTHER_PROJECT}'::uuid ELSE '{PROJECT}'::uuid END,
                     '{LOCAL}', 'work-' || i, '/adopted/work-' || i, 'active',
                     TIMESTAMPTZ '2026-01-02' + i * INTERVAL '1 second'
                   FROM generate_series(1, 50) AS i;"
            ))
            .await?;
        for i in 1..=50 {
            let branch = format!("work-{i}");
            let project = if i == 50 { OTHER_PROJECT } else { PROJECT };
            assert_eq!(
                worktree_branch_owner(&client, project, LOCAL, &branch).await?,
                Some(None)
            );
        }
        for (project, machine, branch) in [
            (OTHER_PROJECT, LOCAL, "old"),
            (PROJECT, REMOTE, "remote"),
            (PROJECT, PRIVATE, "private"),
        ] {
            assert_eq!(
                worktree_branch_owner(&client, project, machine, branch).await?,
                Some(None)
            );
        }
        drop(client);
        driver.await??;
        Ok(())
    }

    async fn get(&self, path: &str, caller: Caller) -> Result<(StatusCode, Value)> {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .body(Body::empty())?;
        request.extensions_mut().insert(Admission::Admitted(caller));
        let response = <CheckoutsFamily as RouteFamily<()>>::serve_claim(
            &self.family,
            &(),
            ([127, 0, 0, 1], 4100).into(),
            request,
        )
        .await
        .expect_err("the family answers the GET claim");
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        Ok((status, serde_json::from_slice(&body)?))
    }
}

fn api_key(machine: Uuid) -> Caller {
    Caller::ApiKey {
        user_id: USER.to_string(),
        machine_id: machine.to_string(),
        key_id: "fixture-admitted-key".into(),
    }
}

#[test]
fn operator_checkout_claim_requires_loopback_and_authentication() {
    let family = CheckoutsFamily::new();
    for path in [ROUTE, CLAIM_SESSION] {
        let claim = <CheckoutsFamily as RouteFamily<()>>::route_claims(&family)
            .iter()
            .find(|claim| claim.path == PathMatch::Exact(path))
            .expect("operator checkout claim");
        assert_eq!(claim.method, Some(Method::GET));
        assert_eq!(claim.peer, PeerRule::LoopbackOnly);
        assert_eq!(claim.credential, Credential::AfterAuthenticate);
    }
}

#[tokio::test]
async fn operator_checkout_route_refuses_browser_agent_and_remote_machine_key() -> Result<()> {
    let fixture = Fixture::open().await?;
    let browser = Caller::Browser {
        user_id: USER.to_string(),
    };
    let agent = Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: "fixture-session".into(),
        project_id: PROJECT.to_string(),
        machine_id: LOCAL.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    });
    for (caller, expected) in [
        (browser, StatusCode::FORBIDDEN),
        (Caller::BreakGlass, StatusCode::FORBIDDEN),
        (agent, StatusCode::UNAUTHORIZED),
        (api_key(REMOTE), StatusCode::FORBIDDEN),
    ] {
        for path in [ROUTE, CLAIM_SESSION] {
            let (status, body) = fixture.get(path, caller.clone()).await?;
            assert_eq!(status, expected);
            assert!(body.get("worktrees").is_none());
            assert!(body.get("session_id").is_none());
        }
    }
    Ok(())
}

#[tokio::test]
async fn claim_session_preserves_the_python_reference_outcomes() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed().await?;
    let first = uuid!("20000000-0000-4000-8000-000000000101");
    let second = uuid!("20000000-0000-4000-8000-000000000102");
    let (client, driver) =
        tokio_postgres::connect(fixture.database.url(), tokio_postgres::NoTls).await?;
    let driver = tokio::spawn(driver);
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
             VALUES ($1, 'first', $3, 'claude', $4, 7, 'active'),
                    ($2, 'second', $3, 'claude', $5, 7, 'active')",
            &[&first, &second, &LOCAL, &PROJECT, &OTHER_PROJECT],
        )
        .await?;
    drop(client);
    driver.await??;

    for (query, id) in [
        (format!("reference=%237&project_id={PROJECT}"), first),
        (format!("reference=&project_id={PROJECT}"), first),
        ("reference=other%237".to_owned(), second),
    ] {
        let path = format!("{CLAIM_SESSION}?{query}");
        let (status, body) = fixture.get(&path, api_key(LOCAL)).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"session_id": id}));
    }

    for (reference, message) in [
        ("missing", "Session 'missing' not found"),
        ("20000000-", "Ambiguous session '20000000-' matches:"),
        (
            "20000000",
            "Cannot resolve session #20000000: project context is required",
        ),
        (
            "%237",
            "Cannot resolve session #7: project context is required",
        ),
    ] {
        let path = format!("{CLAIM_SESSION}?reference={reference}");
        let (status, body) = fixture.get(&path, api_key(LOCAL)).await?;
        assert_eq!(status, StatusCode::OK);
        let error = body["error"]
            .as_str()
            .expect("session reference diagnostic");
        assert!(error.starts_with(message), "{error}");
        assert!(body.get("session_id").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn operator_worktree_list_keeps_adopted_rows_and_filters_before_limit() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed().await?;
    let (status, list) = fixture.get(ROUTE, api_key(LOCAL)).await?;
    assert_eq!(status, StatusCode::OK);
    let rows = list["worktrees"].as_array().expect("worktree rows");
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["branch_name"].as_str().expect("branch name"))
        .collect();
    let expected: Vec<_> = (1..=50).rev().map(|i| format!("work-{i}")).collect();
    assert_eq!(names, expected);
    assert_eq!(rows[0]["worktree_path"], "/adopted/work-50");

    let filtered = format!("{ROUTE}?project_id={OTHER_PROJECT}&status=stale");
    let (status, list) = fixture.get(&filtered, api_key(LOCAL)).await?;
    assert_eq!(status, StatusCode::OK);
    let rows = list["worktrees"].as_array().expect("filtered rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(OLDEST));

    let (status, web) = fixture.get(WEB, api_key(LOCAL)).await?;
    assert_eq!((status, web), (StatusCode::OK, json!({"worktrees": []})));
    Ok(())
}

#[tokio::test]
async fn exact_worktree_lookup_reaches_older_rows_and_reports_owner_mismatch() -> Result<()> {
    let fixture = Fixture::open().await?;
    fixture.seed().await?;
    let (status, found) = fixture
        .get(&format!("{ROUTE}?worktree_id={OLDEST}"), api_key(LOCAL))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(found["worktree"]["id"], json!(OLDEST));
    assert_eq!(found["worktree"]["worktree_path"], "/adopted/old");

    let (status, foreign) = fixture
        .get(&format!("{ROUTE}?worktree_id={REMOTE_ROW}"), api_key(LOCAL))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        foreign,
        json!({
            "success": false,
            "error": format!("Worktree {REMOTE_ROW} belongs to machine {REMOTE}, not current machine {LOCAL}"),
            "error_code": "machine_ownership_mismatch",
            "resource_kind": "worktree",
            "resource_id": REMOTE_ROW,
            "owner_machine_id": REMOTE,
            "current_machine_id": LOCAL,
        })
    );
    for id in [PRIVATE_ROW, MISSING] {
        let (status, body) = fixture
            .get(&format!("{ROUTE}?worktree_id={id}"), api_key(LOCAL))
            .await?;
        assert_eq!((status, body), (StatusCode::OK, json!({"worktree": null})));
    }
    Ok(())
}
