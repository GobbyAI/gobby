use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_daemon::front_door::admission::cookie::token_hash;

use super::*;

const MEMORY: &str = "gobby-memory";
const REVIEW: &str = "gobby-review-learning";

struct OperatorMemory {
    _boot: Boot,
    root: FixtureRoot,
    db: postgres::Client,
    _run: RunDatabase,
    key: String,
}

impl OperatorMemory {
    fn start() -> Result<Self> {
        let run = ready_database().context("operator Memory requires an isolated test hub")?;
        let mut db = client(run.url())?;
        seed(&mut db, true)?;
        let root = memory_fixture_root(run.url(), true)?;
        persist_fixture_epoch(&mut db, &root, &memory_fixture_epoch())?;
        let mut boot = boot_with(&root, "operator-memory", &fixture_path(), |command| {
            command.arg("--operator-memory");
        });
        wait_for_row_matching(&mut boot, root.ports.http, BOOT_WAIT, |row| {
            row["done"] == true && row["restart_recovery_pending"] == false
        })
        .map_err(|seen| anyhow::anyhow!("operator Memory startup: {seen}\n{}", boot.stderr()))?;
        let key = read_hub_database_bootstrap_file(&root.bootstrap_path())?
            .and_then(|bootstrap| bootstrap.api_key)
            .context("startup did not adopt a local API key")?;
        Ok(Self {
            _boot: boot,
            root,
            db,
            _run: run,
            key,
        })
    }

    fn authorization(&self) -> String {
        format!("Authorization: Bearer {}\r\n", self.key)
    }

    fn call(
        &self,
        server: &str,
        tool: &str,
        headers: &str,
        arguments: &Value,
    ) -> Result<(u16, Value)> {
        let reply = request_with_body(
            self.root.ports.http,
            "POST",
            &format!("/api/mcp/{server}/tools/{tool}"),
            &format!("{headers}Content-Type: application/json\r\n"),
            &arguments.to_string(),
        )
        .with_context(|| format!("no response for {server}:{tool}"))?;
        assert!(!self.root.path().join("backend-started").exists());
        Ok(reply)
    }

    fn project(&mut self) -> Result<Uuid> {
        let project = Uuid::new_v4();
        self.db.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&project, &format!("operator-memory-{project}")],
        )?;
        Ok(project)
    }

    fn row(&mut self, memory: Uuid) -> Result<Value> {
        let row: String = self
            .db
            .query_one(
                "SELECT to_jsonb(m)::text FROM memories AS m WHERE id = $1",
                &[&memory],
            )?
            .get(0);
        Ok(serde_json::from_str(&row)?)
    }

    fn memories(&mut self) -> Result<Vec<String>> {
        Ok(self
            .db
            .query(
                "SELECT to_jsonb(m)::text FROM memories AS m ORDER BY id",
                &[],
            )?
            .into_iter()
            .map(|row| row.get(0))
            .collect())
    }
}

fn recorded_arguments(tool: &str) -> Result<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/v3")
        .join(format!("memory_mcp_{tool}_ok.json"));
    let recording: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let arguments = &recording["invocation"]["arguments"];
    anyhow::ensure!(
        arguments.is_object(),
        "missing arguments in {}",
        path.display()
    );
    Ok(arguments.clone())
}

#[test]
fn no_worker_operator_memory_serves_the_seven_recorded_writes() -> Result<()> {
    let mut fixture = OperatorMemory::start()?;
    let operator = fixture.authorization();
    let personal = id(PERSONAL_PROJECT_ID);
    let target = fixture.project()?;
    let mut failures = Vec::new();
    for tool in [
        "create_memory",
        "delete_memory",
        "update_memory",
        "move_memory",
        "promote_memory_to_global",
        "demote_memory_from_global",
        "restore_memory",
    ] {
        let mut arguments = recorded_arguments(tool)?;
        let mut memory = Uuid::new_v4();
        if tool != "create_memory" {
            fixture.db.execute(
                "INSERT INTO memories (id, project_id, content, is_global, deleted_at)
                 VALUES ($1, $2, $3, $4, CASE WHEN $5 THEN now() END)",
                &[
                    &memory,
                    &personal,
                    &format!("Operator Memory write fixture for {tool}"),
                    &(tool == "demote_memory_from_global"),
                    &(tool == "restore_memory"),
                ],
            )?;
            arguments["memory_id"] = json!(memory);
        }
        if tool == "move_memory" {
            arguments["new_project_id"] = json!(target);
        }
        let (status, reply) = fixture.call(MEMORY, tool, &operator, &arguments)?;
        if status != 200 || reply["success"] != true {
            failures.push(format!("{tool}: HTTP {status} {reply}"));
            continue;
        }
        if tool == "create_memory" {
            let answer = &reply["result"]["memory"];
            memory = Uuid::parse_str(answer["id"].as_str().context("created memory id")?)?;
            assert_eq!(answer["project_id"], json!(personal));
        }
        if tool == "delete_memory" {
            assert!(
                fixture
                    .db
                    .query_opt("SELECT id FROM memories WHERE id = $1", &[&memory])?
                    .is_none()
            );
            continue;
        }
        let row = fixture.row(memory)?;
        match tool {
            "create_memory" => {
                assert_eq!(row["content"], arguments["content"]);
                assert_eq!(row["rationale"], arguments["rationale"]);
                assert_eq!(row["project_id"], json!(personal));
                assert!(row["source_session_id"].is_null());
            }
            "update_memory" => assert_eq!(row["tags"], arguments["tags"]),
            "move_memory" => assert_eq!(row["project_id"], json!(target)),
            "promote_memory_to_global" => assert_eq!(row["is_global"], true),
            "demote_memory_from_global" => assert_eq!(row["is_global"], false),
            "restore_memory" => assert!(row["deleted_at"].is_null()),
            _ => unreachable!(),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
fn no_worker_operator_memory_requires_verified_write_authority() -> Result<()> {
    let mut fixture = OperatorMemory::start()?;
    let cookie = Uuid::new_v4().to_string();
    fixture.db.execute(
        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
         VALUES ($1, $2, $3, now() + interval '1 hour')",
        &[&Uuid::new_v4(), &id(USER), &token_hash(&cookie)],
    )?;
    let browser = format!("Cookie: gobby_session={cookie}\r\n");
    let project = fixture.project()?;
    let signing_key = read_capability_signing_key(fixture.root.path())?;
    let agent = memory_maintenance_agent(&mut fixture.db, project, signing_key.as_bytes())?;
    let arguments = recorded_arguments("create_memory")?;
    let before = fixture.memories()?;
    let (anonymous, _) = fixture.call(MEMORY, "create_memory", "", &arguments)?;
    assert_eq!(anonymous, 401);
    let (agent_status, agent_reply) = fixture.call(MEMORY, "create_memory", &agent, &arguments)?;
    assert_eq!(agent_status, 200, "{agent_reply}");
    assert_eq!(
        agent_reply["success"], false,
        "temporary workerless refusal until Python-permitted agent writes have native parity"
    );
    assert_eq!(fixture.memories()?, before);
    // As in Python, an ordinary login cookie may write; without a selector the row is personal.
    let (status, reply) = fixture.call(MEMORY, "create_memory", &browser, &arguments)?;
    assert_eq!((status, &reply["success"]), (200, &json!(true)), "{reply}");
    let created = reply["result"]["memory"]["id"]
        .as_str()
        .context("created memory id")?;
    let row = fixture.row(Uuid::parse_str(created)?)?;
    assert_eq!(row["content"], arguments["content"]);
    assert_eq!(row["project_id"], json!(PERSONAL_PROJECT_ID));
    assert_eq!(row["is_global"], false);
    assert!(row["source_session_id"].is_null());
    assert_eq!(fixture.memories()?.len(), before.len() + 1);
    Ok(())
}

#[test]
fn no_worker_operator_memory_respects_the_dispatch_project_and_global_reach() -> Result<()> {
    let mut fixture = OperatorMemory::start()?;
    let project = fixture.project()?;
    let other = fixture.project()?;
    let headers = format!(
        "{}X-Gobby-Project-Id: {project}\r\n",
        fixture.authorization()
    );
    let create = recorded_arguments("create_memory")?;
    let (status, reply) = fixture.call(MEMORY, "create_memory", &headers, &create)?;
    assert_eq!((status, &reply["success"]), (200, &json!(true)), "{reply}");
    let answer = &reply["result"]["memory"];
    let created = Uuid::parse_str(answer["id"].as_str().context("created memory id")?)?;
    assert_eq!(fixture.row(created)?["project_id"], json!(project));

    let local = Uuid::new_v4();
    let global = Uuid::new_v4();
    fixture.db.execute(
        "INSERT INTO memories (id, project_id, content, is_global)
         VALUES ($1, $3, 'foreign local row', false), ($2, $3, 'foreign global row', true)",
        &[&local, &global, &other],
    )?;
    let before = fixture.row(local)?;
    let tags = json!(["operator-scope-fixture"]);
    let call = |memory| json!({"memory_id": memory, "tags": tags});
    let (status, reply) = fixture.call(MEMORY, "update_memory", &headers, &call(local))?;
    assert_eq!((status, &reply["success"]), (200, &json!(false)), "{reply}");
    assert_eq!(fixture.row(local)?, before);
    let (status, reply) = fixture.call(MEMORY, "update_memory", &headers, &call(global))?;
    assert_eq!((status, &reply["success"]), (200, &json!(true)), "{reply}");
    let row = fixture.row(global)?;
    assert_eq!(row["tags"], tags);
    assert_eq!(row["project_id"], json!(other));
    assert_eq!(row["is_global"], true);
    Ok(())
}

#[test]
fn no_worker_operator_memory_review_learning_requires_a_project() -> Result<()> {
    let mut fixture = OperatorMemory::start()?;
    let operator = fixture.authorization();
    let before = fixture.memories()?;
    let refusal = json!({
        "success": false,
        "error": "Review-learning requires a project context or resolvable session_id",
    });
    let mut failures = Vec::new();
    for tool in [
        "list_check_keys",
        "recall_review_context",
        "recall_review_lessons_by_class",
        "recall_review_lessons_for_files",
        "record_review_lesson",
        "retire_review_lesson",
    ] {
        let arguments = recorded_arguments(tool)?;
        let (status, reply) = fixture.call(REVIEW, tool, &operator, &arguments)?;
        if status != 200 || reply != refusal {
            failures.push(format!("{tool}: HTTP {status} {reply}"));
        }
    }
    let after = fixture.memories()?;
    assert_eq!((failures, after), (Vec::new(), before));

    let cookie = Uuid::new_v4().to_string();
    fixture.db.execute(
        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
         VALUES ($1, $2, $3, now() + interval '1 hour')",
        &[&Uuid::new_v4(), &id(USER), &token_hash(&cookie)],
    )?;
    let browser = format!("Cookie: gobby_session={cookie}\r\n");
    let before = fixture.memories()?;
    let mut failures = Vec::new();
    for tool in [
        "recall_review_context",
        "retire_review_lesson",
        "record_review_lesson",
    ] {
        let arguments = recorded_arguments(tool)?;
        let (status, reply) = fixture.call(REVIEW, tool, &browser, &arguments)?;
        if status != 200 || reply != refusal {
            failures.push(format!("browser {tool}: HTTP {status} {reply}"));
        }
    }
    assert_eq!(
        (failures, fixture.memories()?),
        (Vec::new(), before),
        "unbound browser calls must be refused without changing any memory rows, including Personal"
    );
    Ok(())
}

#[test]
fn no_worker_operator_memory_surface_resolves_the_explicit_session() -> Result<()> {
    let mut fixture = OperatorMemory::start()?;
    let project = fixture.project()?;
    let session = Uuid::new_v4();
    fixture.db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ($1, $2, $3, 'codex', $4, 'active')",
        &[&session, &session.to_string(), &id(MACHINE_ID), &project],
    )?;
    let operator = fixture.authorization();
    let memory = Uuid::new_v4();
    let text = "operator fixture distinctive harbor lantern";
    fixture.db.execute(
        "INSERT INTO memories (id, project_id, content)
         VALUES ($1, $2, $4), ($3, $5, $4)",
        &[
            &memory,
            &project,
            &Uuid::new_v4(),
            &text,
            &id(PERSONAL_PROJECT_ID),
        ],
    )?;
    let arguments = json!({
        "text": text,
        "trigger": "task",
        "session_id": session,
    });
    let (status, reply) = fixture.call(MEMORY, "surface_memories", &operator, &arguments)?;
    assert_eq!((status, &reply["success"]), (200, &json!(true)), "{reply}");
    assert_eq!(reply["result"]["trigger"], "task", "{reply}");
    assert_eq!(reply["result"]["count"], 1, "{reply}");
    assert_eq!(
        reply["result"]["memories"][0]["id"],
        json!(memory),
        "{reply}"
    );

    let cookie = Uuid::new_v4().to_string();
    fixture.db.execute(
        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
         VALUES ($1, $2, $3, now() + interval '1 hour')",
        &[&Uuid::new_v4(), &id(USER), &token_hash(&cookie)],
    )?;
    let browser = format!("Cookie: gobby_session={cookie}\r\n");
    let (browser_status, browser_reply) =
        fixture.call(MEMORY, "surface_memories", &browser, &arguments)?;
    assert_eq!(
        (browser_status, &browser_reply["result"]),
        (status, &reply["result"]),
        "{browser_reply}"
    );
    Ok(())
}
