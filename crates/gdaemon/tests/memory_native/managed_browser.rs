use super::*;
use gobby_core::capability_signing_key::{mint_session_token, write_capability_signing_key};

const RECORDS: &str = "/api/memories";
const SEARCH: &str = "/api/memories/search?q=restore%20fixture";
const SIGNING_KEY: [u8; 32] = [0x7a; 32];

#[test]
fn managed_browser_memory_reads_use_the_requested_project_scope() -> Result<()> {
    let database = ready_database().context("managed browser test requires an isolated hub")?;
    let url = database.url();
    seed_startup(url)?;
    let caller = Uuid::new_v4().to_string();
    let foreign = Uuid::new_v4().to_string();
    let own_record = Uuid::new_v4().to_string();
    let foreign_record = Uuid::new_v4().to_string();
    seed_browser_and_memories(url, &caller, &foreign, &own_record, &foreign_record)?;

    let dependencies = MemoryDependencies::start()?;
    let serve = NoWorker::start(url, true, |root| {
        write_capability_signing_key(root.path(), &SIGNING_KEY)?;
        dependencies.configure(url, root.path())?;
        publish_memory_config(url, root.path(), &root.files_home())?;
        dependencies.verify_active_config(url, root.path())
    })?;
    serve.assert_backend_off();
    let client = agent();
    let key = read_hub_database_bootstrap_file(&serve.root.bootstrap_path())?
        .and_then(|bootstrap| bootstrap.api_key)
        .context("the isolated daemon must publish its operator API key")?;
    let operator = |path: &str| {
        client
            .get(&serve.url(path))
            .set("Authorization", &format!("Bearer {key}"))
    };
    for (id, project) in [
        (&own_record, SEED_PROJECT_ID),
        (&foreign_record, foreign.as_str()),
    ] {
        let record = read_json(operator(&format!("{RECORDS}/{id}")))?;
        assert_eq!(record["id"], json!(id));
        assert_eq!(record["project_id"], project);
    }
    let operator_hits = read_json(operator(SEARCH))?;
    assert!(contains(&operator_hits, "results", &own_record));
    assert!(contains(&operator_hits, "results", &foreign_record));

    let cookie = managed_cookie(&client, &serve, &caller)?;
    let origin = serve.url("");
    let browser = |path: &str| {
        client
            .get(&serve.url(path))
            .set("Cookie", &cookie)
            .set("Origin", &origin)
    };
    let scoped = read_json(browser(&format!("{RECORDS}?project_id={SEED_PROJECT_ID}")))?;
    assert!(contains(&scoped, "memories", &own_record));
    assert!(!contains(&scoped, "memories", &foreign_record));
    assert!(
        matches!(
            browser(&format!("{RECORDS}?project_id={foreign}")).call(),
            Err(ureq::Error::Status(403, _))
        ),
        "explicit foreign project must be refused"
    );
    assert!(
        matches!(
            client
                .post(&serve.url("/api/memories/reconcile"))
                .set("Cookie", &cookie)
                .set("Origin", &origin)
                .set("Content-Type", "application/json")
                .send_string("{}"),
            Err(ureq::Error::Status(403, _))
        ),
        "managed login must remain read-only"
    );

    let all = read_json(browser(RECORDS))?;
    assert!(contains(&all, "memories", &own_record));
    assert!(contains(&all, "memories", &foreign_record));
    let direct = read_json(browser(&format!("{RECORDS}/{foreign_record}")))?;
    assert_eq!(direct["id"], json!(foreign_record));
    let hits = read_json(browser(SEARCH))?;
    assert!(contains(&hits, "results", &own_record));
    assert!(contains(&hits, "results", &foreign_record));
    for path in ["/api/memories/stats", "/api/memories/graph/counts"] {
        assert_eq!(
            read_json(browser(path))?,
            read_json(operator(path))?,
            "{path}"
        );
    }
    serve.assert_backend_off();
    serve.stop()
}

fn seed_browser_and_memories(
    url: &str,
    caller: &str,
    foreign: &str,
    own_record: &str,
    foreign_record: &str,
) -> Result<()> {
    let mut db = connect_readwrite_without_grant(url)?;
    db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         SELECT $1::text::uuid, 'managed-memory-fixture', id FROM users
         WHERE email = 'test-user@gobby.local'
         ON CONFLICT (id) DO NOTHING",
        &[&SEED_MACHINE_ID],
    )?;
    db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ($1::text::uuid, $1, $2::text::uuid, 'codex', $3::text::uuid, 'active')",
        &[&caller, &SEED_MACHINE_ID, &SEED_PROJECT_ID],
    )?;
    db.execute(
        "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'foreign-managed-memory-fixture')",
        &[&foreign],
    )?;
    for (id, project) in [(own_record, SEED_PROJECT_ID), (foreign_record, foreign)] {
        db.execute(
            "INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type)
             VALUES ($1::text::uuid, $2::text::uuid, false, 'fact', 'restore fixture', 'user')",
            &[&id, &project],
        )?;
    }
    Ok(())
}

fn managed_cookie(client: &ureq::Agent, serve: &NoWorker, caller: &str) -> Result<String> {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
    let token = mint_session_token(
        &SIGNING_KEY,
        caller,
        SEED_PROJECT_ID,
        SEED_MACHINE_ID,
        i64::try_from(now.as_secs())?,
        3600,
    );
    let link = client
        .post(&serve.url("/api/auth/sign-in-link"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("X-Gobby-Caller-Project-Id", SEED_PROJECT_ID)
        .set("X-Gobby-Session-Id", caller)
        .call()
        .map_err(|_| anyhow::anyhow!("Native managed sign-in mint failed"))?;
    assert_eq!(link.status(), 200);
    let body: Value = serde_json::from_reader(link.into_reader())?;
    let url = body["url"]
        .as_str()
        .context("managed sign-in response omitted its URL")?;
    ensure!(
        url.starts_with(&serve.url("/api/auth/sign-in?")),
        "managed link changed origin"
    );
    let consumed = client
        .get(url)
        .call()
        .map_err(|_| anyhow::anyhow!("Native managed sign-in consume failed"))?;
    assert_eq!(consumed.status(), 303);
    let cookie = consumed
        .header("Set-Cookie")
        .and_then(|value| value.split(';').next())
        .context("managed sign-in response omitted its cookie")?;
    ensure!(
        cookie.starts_with("gobby_session=browser-testing."),
        "expected managed session cookie"
    );
    Ok(cookie.to_owned())
}

fn read_json(request: ureq::Request) -> Result<Value> {
    let response = request.call()?;
    assert_eq!(response.status(), 200);
    Ok(serde_json::from_reader(response.into_reader())?)
}

fn contains(response: &Value, key: &str, id: &str) -> bool {
    response[key]
        .as_array()
        .expect("memory response rows")
        .iter()
        .any(|row| row["id"].as_str() == Some(id))
}
