//! Rule import, export and audit through the native operator route family.

use super::*;

const IMPORT: &str = "/api/rules/import";
const EXPORT: &str = "/api/rules?view=export";
const AUDIT: &str = "/api/rules/audit/entries";
const IMPORTED: &str = "synthetic-operator-import";

#[tokio::test]
async fn default_rule_list_retains_its_wire_bytes() -> Result<()> {
    let fixture = Fixture::open().await?;
    let response = fixture.send(Method::GET, RULES, &Value::Null, None).await?;
    status(&response, 200, "existing default list");
    let expected = json!({
        "count": 0,
        "rules": [],
        "enforcement_enabled": true,
        "aggregate_blocks": true,
        "status": "success",
    });
    assert_eq!(response.raw, serde_json::to_vec(&expected)?);
    Ok(())
}

#[tokio::test]
async fn export_keeps_full_body_and_sources_across_scopes() -> Result<()> {
    let fixture = Fixture::open().await?;
    let group = "synthetic-export-group";
    let mut body = definition(group);
    body["schema_version"] = json!(1);
    seed(&fixture, PROBE, None, true, group, &body).await?;
    seed(&fixture, PROBE, Some(CLAIM), false, group, &body).await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE rule_definitions SET sources = $2 WHERE name = $1",
            &[&PROBE, &json!(["codex"])],
        )
        .await?;

    let reply = fixture
        .send(Method::GET, EXPORT, &Value::Null, None)
        .await?;
    status(&reply, 200, "export across scopes");
    assert_eq!(reply.body["view"], "export");
    let rules = reply.body["rules"].as_array().context("export rules")?;
    assert_eq!(rules.len(), 2);
    for rule in rules {
        assert_eq!(rule["body"], body);
        assert_eq!(rule["sources"], json!(["codex"]));
    }
    assert!(
        rules
            .iter()
            .any(|rule| rule["project_id"].is_null() && rule["enabled"] == true)
    );
    assert!(
        rules
            .iter()
            .any(|rule| rule["project_id"] == CLAIM.to_string() && rule["enabled"] == false)
    );
    Ok(())
}

#[tokio::test]
async fn browser_and_agent_cannot_use_operator_rule_file_routes() -> Result<()> {
    let fixture = Fixture::open().await?;
    let cookie = fixture.confined_cookie(&CLAIM.to_string());
    for (method, path) in [
        (Method::POST, IMPORT),
        (Method::GET, EXPORT),
        (Method::GET, "/api/rules?view=export&view=default"),
        (Method::GET, "/api/rules/audit/entries?limit=invalid"),
    ] {
        let reply = fixture
            .send(method.clone(), path, &Value::Null, Some(&cookie))
            .await?;
        status(&reply, 403, "browser operator-route refusal");
        let reply = fixture.send_agent(method, path, &Value::Null).await?;
        status(&reply, 401, "agent operator-route refusal");
        assert!(reply.body.to_string().contains("route_not_permitted"));
    }
    assert_eq!(fixture.relays(), 0);
    Ok(())
}

fn import_request(yaml: &str) -> Value {
    json!({"yaml": yaml, "path": "/tmp/synthetic-rules.yaml", "project_id": null})
}

#[tokio::test]
async fn ad_hoc_import_reports_counts_and_ignores_a_named_nongrouped_document() -> Result<()> {
    let fixture = Fixture::open().await?;
    let payload = import_request("name: synthetic-operator-import\nevent: task_close\n");
    let skipped = fixture.send(Method::POST, IMPORT, &payload, None).await?;
    status(&skipped, 200, "ad hoc nongrouped document");
    assert_eq!(skipped.body["synced"], 0);
    assert_eq!(skipped.body["updated"], 0);

    let payload = import_request(concat!(
        "name: ignored-file-name\n",
        "rules:\n",
        "  synthetic-operator-import:\n",
        "    event: task_close\n",
        "    when: 'False'\n",
        "    effects: [{type: block, reason: synthetic}]\n",
    ));
    let created = fixture.send(Method::POST, IMPORT, &payload, None).await?;
    status(&created, 200, "grouped document that has a top-level name");
    assert_eq!(created.body["synced"], 1);
    assert_eq!(created.body["updated"], 0);
    let repeated = fixture.send(Method::POST, IMPORT, &payload, None).await?;
    status(&repeated, 200, "reimport identical rule");
    assert_eq!(repeated.body["synced"], 0);
    assert_eq!(repeated.body["updated"], 0);
    let row = fixture
        .pool
        .get()
        .await?
        .query_one(
            "SELECT project_id, tags FROM rule_definitions WHERE name = $1",
            &[&IMPORTED],
        )
        .await?;
    assert!(row.get::<_, Option<Uuid>>("project_id").is_none());
    assert_eq!(row.get::<_, Value>("tags"), json!(["user"]));
    Ok(())
}

#[tokio::test]
async fn audit_zero_limit_and_bad_filters_have_clean_results() -> Result<()> {
    let fixture = Fixture::open().await?;
    let empty = fixture
        .send(
            Method::GET,
            &format!("{AUDIT}?session_id=&limit=0"),
            &Value::Null,
            None,
        )
        .await?;
    status(&empty, 200, "empty session filter and zero limit");
    assert_eq!(empty.body["entries"], json!([]));
    for filter in ["limit=-1", "session_id=bad-id"] {
        let response = fixture
            .send(
                Method::GET,
                &format!("{AUDIT}?{filter}"),
                &Value::Null,
                None,
            )
            .await?;
        status(&response, 400, "invalid audit filter");
    }
    Ok(())
}

#[tokio::test]
async fn ad_hoc_import_reports_invalid_entries_and_writes_valid_siblings() -> Result<()> {
    let fixture = Fixture::open().await?;
    let payload = import_request(concat!(
        "rules:\n",
        "  synthetic-invalid-entry: 7\n",
        "  synthetic-unrelated-entry: false\n",
        "  synthetic-operator-import:\n",
        "    event: task_close\n",
        "    when: 'False'\n",
        "    effects: [{type: block, reason: synthetic}]\n",
    ));
    let reply = fixture.send(Method::POST, IMPORT, &payload, None).await?;
    status(&reply, 200, "result includes per-rule failures");
    assert_eq!(reply.body["synced"], 1);
    assert_eq!(reply.body["updated"], 0);
    let errors = reply.body["errors"].as_array().context("import errors")?;
    assert_eq!(errors.len(), 2);
    assert!(errors.iter().any(|error| {
        error
            .as_str()
            .is_some_and(|error| error.contains("synthetic-invalid-entry"))
    }));
    assert!(errors.iter().any(|error| {
        error
            .as_str()
            .is_some_and(|error| error.contains("synthetic-unrelated-entry"))
    }));
    let row = fixture
        .pool
        .get()
        .await?
        .query_one("SELECT name FROM rule_definitions", &[])
        .await?;
    assert_eq!(row.get::<_, String>("name"), IMPORTED);
    Ok(())
}

#[tokio::test]
async fn audit_filters_the_session_before_ordering_and_limiting_rows() -> Result<()> {
    let fixture = Fixture::open().await?;
    let client = fixture.pool.get().await?;
    let owner = Uuid::from_u128(0x2a400000000040008000000000000110);
    let machine = Uuid::from_u128(0x2a400000000040008000000000000111);
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'rules@example.test', 'Rules Fixture', 'unused')",
        &[&owner],
    ).await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &owner],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-rules-audit')",
            &[&CLAIM],
        )
        .await?;
    for (session, external_id) in [(CLAIM, "rule-audit-claim"), (FOREIGN, "rule-audit-foreign")] {
        client.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES ($1, $2, $3, 'codex', $4)",
            &[&session, &external_id, &machine, &CLAIM],
        ).await?;
    }
    for (session, reason, timestamp) in [
        (CLAIM, "older local", "2026-12-31T08:00:01+00:00"),
        (CLAIM, "newer local", "2026-12-31T08:00:02+00:00"),
        (FOREIGN, "foreign", "2026-12-31T08:00:03+00:00"),
    ] {
        client.execute(
            "INSERT INTO workflow_audit_log (session_id, step, event_type, result, reason, timestamp)
             VALUES ($1, 'fixture', 'session_start', 'allow', $2, $3::text::timestamptz)",
            &[&session, &reason, &timestamp],
        ).await?;
    }
    drop(client);

    let path = format!("{AUDIT}?session_id={CLAIM}&limit=1");
    let reply = fixture.send(Method::GET, &path, &Value::Null, None).await?;
    status(&reply, 200, "filter, then limit newest first");
    let entries = reply.body["entries"].as_array().context("audit entries")?;
    assert_eq!(entries.len(), 1);
    let id = entries[0]["id"].as_i64().context("audit id")?;
    assert_eq!(
        entries[0],
        json!({
            "id": id,
            "timestamp": "2026-12-31T08:00:02+00:00",
            "event_type": "session_start",
            "tool_name": null,
            "rule_id": null,
            "result": "allow",
            "reason": "newer local",
        })
    );
    Ok(())
}

async fn registered_import_checkout(fixture: &Fixture) -> Result<(Uuid, std::path::PathBuf)> {
    let client = fixture.pool.get().await?;
    let owner = Uuid::from_u128(0x2a400000000040008000000000000001);
    let machine = Uuid::from_u128(0x2a400000000040008000000000000002);
    client.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'canonical@example.test', 'Canonical Fixture', 'unused') ON CONFLICT (id) DO NOTHING",
        &[&owner],
    ).await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
            &[&machine, &owner],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-canonical-rules')",
            &[&CLAIM],
        )
        .await?;
    let root = fixture.home().canonicalize()?.join("synthetic-checkout");
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES ($1, $2, $3)",
            &[&machine, &CLAIM, &root.to_string_lossy().as_ref()],
        )
        .await?;
    drop(client);

    Ok((machine, root))
}

#[tokio::test]
async fn canonical_import_marks_project_rows_and_preserves_pinned_enabled_state() -> Result<()> {
    let fixture = Fixture::open().await?;
    let (machine, root) = registered_import_checkout(&fixture).await?;

    let path = root.join(".gobby/workflows/rules/fixture.yaml");
    assert!(!path.exists(), "the daemon must use uploaded bytes");
    let payload = json!({
        "path": path,
        "project_id": CLAIM,
        "machine_id": machine,
        "yaml": concat!(
            "rules:\n",
            "  synthetic-operator-import:\n",
            "    description: original\n",
            "    event: task_close\n",
            "    when: 'False'\n",
            "    effects: [{type: block, reason: synthetic}]\n",
        ),
    });
    let created = fixture.send(Method::POST, IMPORT, &payload, None).await?;
    status(&created, 200, "create canonical project rule");
    assert_eq!(created.body["project_id"], CLAIM.to_string());
    assert_eq!(created.body["synced"], 1);
    assert_eq!(created.body["updated"], 0);

    fixture.pool.get().await?.execute(
        "UPDATE rule_definitions SET enabled = false, enabled_pinned = true, tags = '[\"user\"]' WHERE name = $1",
        &[&IMPORTED],
    ).await?;
    let marked = fixture.send(Method::POST, IMPORT, &payload, None).await?;
    status(&marked, 200, "reapply canonical provenance");
    assert_eq!(marked.body["synced"], 0);
    assert_eq!(marked.body["updated"], 0);

    let mut changed = payload;
    changed["yaml"] = json!(
        changed["yaml"]
            .as_str()
            .context("fixture YAML")?
            .replace("original", "updated")
    );
    let updated = fixture.send(Method::POST, IMPORT, &changed, None).await?;
    status(&updated, 200, "update canonical project rule");
    assert_eq!(updated.body["synced"], 0);
    assert_eq!(updated.body["updated"], 1);
    let row = fixture.pool.get().await?.query_one(
        "SELECT project_id, description, enabled, enabled_pinned, tags FROM rule_definitions WHERE name = $1",
        &[&IMPORTED],
    ).await?;
    assert_eq!(row.get::<_, Uuid>("project_id"), CLAIM);
    assert_eq!(row.get::<_, String>("description"), "updated");
    assert!(!row.get::<_, bool>("enabled"));
    assert!(row.get::<_, bool>("enabled_pinned"));
    let tags: Value = row.get("tags");
    assert!(
        tags.as_array()
            .context("rule tags")?
            .contains(&json!("project-workflow-import"))
    );
    Ok(())
}

#[tokio::test]
async fn canonical_preflight_refuses_collisions_and_ad_hoc_adopts_global_rows() -> Result<()> {
    const COLLISION: &str = "synthetic-collision-probe";
    const ADOPT: &str = "synthetic-global-adoption-probe";
    let fixture = Fixture::open().await?;
    let (machine, root) = registered_import_checkout(&fixture).await?;
    let body = definition("synthetic-import-scope");
    seed(&fixture, COLLISION, None, true, "gobby", &body).await?;
    seed(&fixture, ADOPT, None, true, "user", &body).await?;
    seed(&fixture, IMPORTED, Some(CLAIM), true, "user", &body).await?;
    let yaml = concat!(
        "rules:\n",
        "  synthetic-operator-import:\n",
        "    description: refresh existing\n",
        "    event: task_close\n",
        "    effects: [{type: block, reason: synthetic}]\n",
        "  synthetic-global-adoption-probe:\n",
        "    description: adopted scoped row\n",
        "    event: task_close\n",
        "    effects: [{type: block, reason: synthetic}]\n",
        "  synthetic-collision-probe:\n",
        "    event: task_close\n",
        "    effects: [{type: block, reason: synthetic}]\n",
    );
    let canonical = json!({
        "path": root.join(".gobby/workflows/rules/fixture.yaml"),
        "project_id": CLAIM,
        "machine_id": machine,
        "yaml": yaml,
    });
    let refused = fixture.send(Method::POST, IMPORT, &canonical, None).await?;
    assert!((400..500).contains(&refused.status), "{}", refused.body);
    assert!(refused.body.to_string().contains("override: true"));
    let client = fixture.pool.get().await?;
    let untouched = client
        .query_one(
            "SELECT description, tags FROM rule_definitions WHERE name = $1 AND project_id = $2",
            &[&IMPORTED, &CLAIM],
        )
        .await?;
    assert!(untouched.get::<_, Option<String>>("description").is_none());
    assert_eq!(untouched.get::<_, Value>("tags"), json!(["user"]));
    let global = client
        .query_one(
            "SELECT id, project_id FROM rule_definitions WHERE name = $1",
            &[&ADOPT],
        )
        .await?;
    assert!(global.get::<_, Option<Uuid>>("project_id").is_none());
    let existing_id: Uuid = global.get("id");
    drop(client);

    let mut ad_hoc = canonical;
    ad_hoc["path"] = json!(root.join("fixture.yaml"));
    let imported = fixture.send(Method::POST, IMPORT, &ad_hoc, None).await?;
    status(
        &imported,
        200,
        "ad hoc import skips the collision and updates both valid rows",
    );
    assert_eq!(imported.body["synced"], 0);
    assert_eq!(imported.body["updated"], 2);
    let client = fixture.pool.get().await?;
    let adopted = client
        .query_one(
            "SELECT id, project_id, description, tags FROM rule_definitions WHERE name = $1",
            &[&ADOPT],
        )
        .await?;
    assert_eq!(adopted.get::<_, Uuid>("id"), existing_id);
    assert_eq!(adopted.get::<_, Uuid>("project_id"), CLAIM);
    assert_eq!(
        adopted.get::<_, String>("description"),
        "adopted scoped row"
    );
    assert_eq!(adopted.get::<_, Value>("tags"), json!(["user"]));
    let skipped = client
        .query_one(
            "SELECT project_id FROM rule_definitions WHERE name = $1",
            &[&COLLISION],
        )
        .await?;
    assert!(skipped.get::<_, Option<Uuid>>("project_id").is_none());
    Ok(())
}

#[tokio::test]
async fn export_group_selects_rows_in_priority_then_name_order() -> Result<()> {
    let fixture = Fixture::open().await?;
    let group = "fixture-export-group";
    for (name, row_group, priority) in [
        ("fixture-alpha", group, 20_i32),
        ("fixture-beta", group, 10),
        ("fixture-gamma", group, 10),
        ("fixture-excluded", "fixture-other-group", 1),
    ] {
        seed(
            &fixture,
            name,
            None,
            true,
            row_group,
            &definition(row_group),
        )
        .await?;
        fixture
            .pool
            .get()
            .await?
            .execute(
                "UPDATE rule_definitions SET priority = $2 WHERE name = $1",
                &[&name, &priority],
            )
            .await?;
    }
    let reply = fixture
        .send(
            Method::GET,
            &format!("{EXPORT}&group={group}"),
            &Value::Null,
            None,
        )
        .await?;
    status(&reply, 200, "selected export group");
    assert_eq!(reply.body["view"], "export");
    let names: Vec<_> = reply.body["rules"]
        .as_array()
        .context("export rules")?
        .iter()
        .map(|row| row["name"].as_str().context("rule name"))
        .collect::<Result<_>>()?;
    assert_eq!(names, ["fixture-beta", "fixture-gamma", "fixture-alpha"]);
    Ok(())
}
