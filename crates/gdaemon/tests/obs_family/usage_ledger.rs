use super::*;

async fn replay(name: &str) -> Result<()> {
    let case = Case::load(format!("obs_usage_ledger_{name}"))?;
    let db = open_db().await?;
    if case.fixture["seed"].is_array() {
        case.seed(&db).await?;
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
    let reply = door.request(request.body(Body::empty())?).await?;
    case.assert_status(&reply);
    case.assert_body(&case.fixture["response"]["body"], &reply.json()?);
    Ok(())
}

macro_rules! ledger_cases {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() -> Result<()> {
                replay(stringify!($name)).await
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
