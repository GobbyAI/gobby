use super::*;
use gobby_test_support::credentials::{mint_session_token, write_capability_signing_key};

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
    let dependencies = MemoryDependencies::start()?;
    let serve = NoWorker::start(url, true, |root| {
        write_capability_signing_key(root.path(), &SIGNING_KEY)?;
        dependencies.configure(url, root.path())?;
        publish_memory_config(url, root.path(), &root.files_home())?;
        dependencies.verify_active_config(url, root.path())?;
        select_native_observability(root)
    })?;
    serve.assert_backend_off();
    let client = agent();
    let key = read_hub_database_bootstrap_file(&serve.root.bootstrap_path())?
        .and_then(|bootstrap| bootstrap.api_key)
        .context("the isolated daemon must publish its operator API key")?;
    let origin = serve.url("");
    let exchange = |method: &str, path: &str, headers: &Value, body: Value| {
        let case = json!({
            "name": "managed_browser_memory_read",
            "request": {
                "method": method, "path": path, "query": {}, "headers": headers, "body": body,
            },
        });
        send_case(&client, &origin, &case, &Credentials::default())
    };
    let bearer = json!({"Authorization": format!("Bearer {key}")});
    let stats = "/api/memories/stats";
    let first = exchange("GET", stats, &bearer, Value::Null)?;
    if first["response"]["status"] == 503 {
        let config = exchange("GET", "/api/admin/config", &bearer, Value::Null)?;
        let progress = exchange("GET", "/api/admin/startup-progress", &bearer, Value::Null)?;
        eprintln!(
            "GET {stats} returned 503: code={}, applied_test_mode={}, recovery_pending={}",
            first["response"]["body"]["code"],
            config["response"]["body"]["server"]["test_mode"],
            progress["response"]["body"]["restart_recovery_pending"],
        );
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut response = first;
        while response["response"]["status"] == 503 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            response = exchange("GET", stats, &bearer, Value::Null)?;
        }
        read_json(stats, response);
    } else {
        read_json(stats, first);
    }
    seed_browser_and_memories(url, &caller, &foreign, &own_record, &foreign_record)?;
    let operator = |path: &str| -> Result<Value> {
        Ok(read_json(
            path,
            exchange("GET", path, &bearer, Value::Null)?,
        ))
    };
    for (id, project) in [
        (&own_record, SEED_PROJECT_ID),
        (&foreign_record, foreign.as_str()),
    ] {
        let record = operator(&format!("{RECORDS}/{id}"))?;
        assert_eq!(record["id"], json!(id));
        assert_eq!(record["project_id"], project);
    }
    let operator_hits = operator(SEARCH)?;
    assert!(contains(&operator_hits, "results", &own_record));
    assert!(contains(&operator_hits, "results", &foreign_record));

    let cookie = managed_cookie(&serve, &caller)?;
    let browser_headers = json!({"Cookie": cookie, "Origin": origin});
    let browser = |path: &str| -> Result<Value> {
        Ok(read_json(
            path,
            exchange("GET", path, &browser_headers, Value::Null)?,
        ))
    };
    let scoped = browser(&format!("{RECORDS}?project_id={SEED_PROJECT_ID}"))?;
    assert!(contains(&scoped, "memories", &own_record));
    assert!(!contains(&scoped, "memories", &foreign_record));
    let refused_scope = exchange(
        "GET",
        &format!("{RECORDS}?project_id={foreign}"),
        &browser_headers,
        Value::Null,
    )?;
    assert_eq!(
        refused_scope["response"]["status"], 403,
        "explicit foreign project must be refused"
    );
    let refused_write = exchange(
        "POST",
        "/api/memories/reconcile",
        &browser_headers,
        json!({}),
    )?;
    assert_eq!(
        refused_write["response"]["status"], 403,
        "managed login must remain read-only"
    );

    let all = browser(RECORDS)?;
    assert!(contains(&all, "memories", &own_record));
    assert!(contains(&all, "memories", &foreign_record));
    let direct = browser(&format!("{RECORDS}/{foreign_record}"))?;
    assert_eq!(direct["id"], json!(foreign_record));
    let hits = browser(SEARCH)?;
    assert!(contains(&hits, "results", &own_record));
    assert!(contains(&hits, "results", &foreign_record));
    for path in ["/api/memories/stats", "/api/memories/graph/counts"] {
        assert_eq!(browser(path)?, operator(path)?, "{path}");
    }
    serve.assert_backend_off();
    serve.stop()
}

fn select_native_observability(root: &FixtureRoot) -> Result<()> {
    let path = root.bootstrap_path();
    let mut bootstrap: Value = serde_json::from_slice(&fs::read(&path)?)?;
    bootstrap["front_door"]["routes"]["obs"] = json!("native");
    fs::write(path, serde_json::to_vec(&bootstrap)?)?;
    Ok(())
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

fn managed_cookie(serve: &NoWorker, caller: &str) -> Result<String> {
    let client = agent();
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

fn read_json(path: &str, mut exchange: Value) -> Value {
    assert_eq!(
        exchange["response"]["status"], 200,
        "GET {path}, response code {}",
        exchange["response"]["body"]["code"]
    );
    exchange["response"]["body"].take()
}

fn contains(response: &Value, key: &str, id: &str) -> bool {
    response[key]
        .as_array()
        .expect("memory response rows")
        .iter()
        .any(|row| row["id"].as_str() == Some(id))
}
