use super::*;

enum ScopeProbe {
    ConfinedBrowser,
    Agent,
}

async fn replay(name: &str, probe: Option<ScopeProbe>) -> Result<Value> {
    let mut case = Case::load(format!("obs_usage_ledger_{name}"))?;
    let holder_session = case.fixture["request"]["query"]["session_id"] == "@session_id:holder@";
    if holder_session {
        case.fixture["request"]["query"]["session_id"] = json!(SESSION);
    }
    let db = open_db().await?;
    if case.fixture["seed"].is_array() {
        case.seed_identity(&db).await?;
        if holder_session {
            let external_id = format!("obs_usage_ledger_{name}/holder");
            db.client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, project_id, source)
                     VALUES ($1, $2, $3, $4, 'codex')",
                    &[&SESSION, &external_id, &MACHINE, &case.project],
                )
                .await?;
        }
        case.seed_rows(&db).await?;
        seed_operator_session(&db).await?;
    } else if case.fixture["credential"] == "operator" {
        seed_operator(&db).await?;
    }
    let door = ObsDoor::new(&db).await?;
    let cookie = match case.fixture["credential"].as_str() {
        Some("operator") => Some(format!("gobby_session={TOKEN}")),
        Some("browser:holder") => Some(door.confined_cookie(case.project)),
        Some("none") => None,
        other => anyhow::bail!("unexpected ledger credential {other:?}"),
    };
    let mut request = Request::get(case_uri(&case)?).header("host", "127.0.0.1:60887");
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    for (name, value) in case.fixture["request"]["headers"]
        .as_object()
        .context("recorded ledger headers")?
    {
        request = request.header(
            name.as_str(),
            value.as_str().context("recorded header value")?,
        );
    }
    if probe.is_some() {
        request = request.header("X-Gobby-Project-Id", Uuid::from_u128(99).to_string());
    }
    let mut request = request.body(Body::empty())?;
    let reply = if let Some(probe) = probe {
        use gobby_core::admission::{Admission, Caller, Confinement};

        // Exercise the native claim with an already-verified caller.
        let caller = match probe {
            ScopeProbe::ConfinedBrowser => Caller::BrowserConfined(Confinement {
                user_id: USER.to_string(),
                project_id: case.project.to_string(),
                session_id: Some(SESSION.to_string()),
                run_id: None,
                expires_at: 1_700_003_600,
            }),
            ScopeProbe::Agent => Caller::Agent(AgentClaims {
                kind: "session".into(),
                session_id: SESSION.to_string(),
                project_id: case.project.to_string(),
                machine_id: MACHINE.to_string(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 1_700_000_000,
                exp: 1_700_003_600,
            }),
        };
        request.extensions_mut().insert(Admission::Admitted(caller));
        let Err(response) =
            RouteFamily::<()>::serve_claim(&gobby_obs::OBS, &(), PEER.parse()?, request).await
        else {
            anyhow::bail!("OBS did not handle the usage ledger claim");
        };
        let (parts, body) = response.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            bytes: to_bytes(body, 1 << 20).await?,
        }
    } else {
        door.request(request).await?
    };
    case.assert_status(&reply);
    let body = reply.json()?;
    case.assert_body(&case.fixture["response"]["body"], &body);
    Ok(body)
}

macro_rules! ledger_cases {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() -> Result<()> {
                replay(stringify!($name), None).await?;
                Ok(())
            }
        )+
    };
}

ledger_cases!(
    session,
    session_paged,
    task,
    no_scope,
    both_scopes,
    session_not_uuid,
    malformed_cursor,
    session_ref_operator,
    scoped_foreign_session,
    scoped_own_session,
    browser_foreign_session,
    browser_foreign_task,
    browser_own_session,
    none,
);

#[tokio::test]
async fn conflicting_selector_keeps_confined_browser_project() -> Result<()> {
    let body = replay("browser_own_session", Some(ScopeProbe::ConfinedBrowser)).await?;
    assert_eq!(body["scope"]["session_id"], json!(SESSION));
    Ok(())
}

#[tokio::test]
async fn conflicting_selector_keeps_agent_project() -> Result<()> {
    let body = replay("browser_own_session", Some(ScopeProbe::Agent)).await?;
    assert_eq!(body["scope"]["session_id"], json!(SESSION));
    Ok(())
}

#[tokio::test]
async fn operator_project_selector_requires_a_uuid() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let door = ObsDoor::new(&db).await?;
    let request = Request::get(format!("/api/admin/usage/ledger?session_id={SESSION}"))
        .header("host", "127.0.0.1:60887")
        .header("cookie", format!("gobby_session={TOKEN}"))
        .header("X-Gobby-Project-Id", "invalid-project")
        .body(Body::empty())?;
    let reply = door.request(request).await?;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.json()?["detail"], "Invalid calling project");
    Ok(())
}
