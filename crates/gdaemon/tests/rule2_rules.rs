//! Registry contracts driven through the production front door with isolated state.

use anyhow::{Context, Result};
use axum::http::Method;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_postgres::Client;
use uuid::Uuid;

use super::rule2_support::{Fixture, Reply};
use crate::common::rest_fixture::AGENT_SESSION;
use crate::mcp_intercept::CALLER_PROJECT;

const RULES: &str = "/api/rules";
const PROBE: &str = "synthetic-registry-probe";
const DETAIL: &str = "/api/rules/synthetic-registry-probe";
const TOGGLE: &str = "/api/rules/synthetic-registry-probe/toggle";
const BULK: &str = "/api/rules/bulk-toggle";
const CLAIM: Uuid = Uuid::from_u128(0x2a400000000040008000000000000101);
const FOREIGN: Uuid = Uuid::from_u128(0x2a400000000040008000000000000102);
const SENTINEL: &str = "fixture database failure detail";
const SERVER: &str = "gobby-workflows";
const RESERVED_WRITER: &str = "Rule effects cannot write reserved workflow variable '_agent_type'";

fn definition(group: &str) -> Value {
    json!({
        "event": "task_close",
        "group": group,
        "when": "False",
        "effects": [{"type": "block", "reason": "synthetic"}]
    })
}

fn reserved_definition() -> Value {
    let mut body = definition("synthetic-group");
    body["event"] = json!("before_tool");
    body["effects"] =
        json!([{"type": "set_variable", "variable": "_agent_type", "value": "synthetic"}]);
    body
}

fn session_caller() -> ToolContext {
    ToolContext {
        caller: Some(ToolCaller::Session {
            session_id: AGENT_SESSION.into(),
            project_id: CALLER_PROJECT.into(),
            user_id: None,
        }),
        ..ToolContext::default()
    }
}

async fn expect_reserved_mcp_toggle(fixture: &Fixture) {
    let result = fixture
        .registry
        .call(
            SERVER,
            "toggle_rule",
            session_caller(),
            json!({"name": PROBE, "enabled": false}),
        )
        .await;
    assert!(
        matches!(&result, Err(ToolError::Failed { message, .. }) if message == RESERVED_WRITER),
        "stored reserved writer must refuse without the HTTP operator marker: {result:?}"
    );
}

async fn seed(
    fixture: &Fixture,
    name: &str,
    project: Option<Uuid>,
    enabled: bool,
    group: &str,
    body: &Value,
) -> Result<()> {
    let client = fixture.pool.get().await?;
    if let Some(project) = project {
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
                &[&project, &project.to_string()],
            )
            .await?;
    }
    client
        .execute(
            "INSERT INTO rule_definitions (id, name, project_id, enabled, tags, definition_json) \
         VALUES (gen_random_uuid(), $1, $2, $3, $4, $5)",
            &[&name, &project, &enabled, &json!([group]), &body],
        )
        .await?;
    Ok(())
}

async fn stored(fixture: &Fixture) -> Result<Value> {
    let client = fixture.pool.get().await?;
    let row = client.query_one(
        "SELECT jsonb_build_object(\
           'rules', COALESCE((SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM rule_definitions r), '[]'),\
           'revision', COALESCE((SELECT revision FROM definition_revisions WHERE domain = 'rules'), 0)\
         )", &[],
    ).await?;
    Ok(row.get(0))
}

fn status(reply: &Reply, expected: u16, label: &str) {
    assert_eq!(reply.status, expected, "{label}: {}", reply.body);
}

#[tokio::test]
async fn all_rule_routes_replay_with_scope_and_effects() -> Result<()> {
    let fixture = Fixture::open().await?;
    let body = definition("synthetic-group");
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let create = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&create, 201, "create");
    let id: Uuid = create.body["rule"]["id"]
        .as_str()
        .context("created rule id")?
        .parse()?;
    let mut detail = json!({
        "id": id.to_string(),
        "name": PROBE,
        "description": null,
        "event": "task_close",
        "group": "synthetic-group",
        "when": "False",
        "match": null,
        "effects": [{"type": "block", "reason": "synthetic"}],
        "audience": null,
        "agent_scope": null,
        "enabled": true,
        "priority": 100,
        "source": "custom",
        "tags": ["user"],
        "project_id": null,
        "warnings": [],
    });
    assert_eq!(create.body, json!({"status": "success", "rule": detail}));
    let after_create = stored(&fixture).await?;
    let frames = fixture.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "workflow_event");
    assert_eq!(frames[0]["event"], "rule_created");
    assert_eq!(frames[0]["definition_id"], id.to_string());
    assert_eq!(after_create["rules"][0]["id"], id.to_string());
    assert_eq!(
        after_create["rules"][0]["definition_json"]["event"],
        body["event"]
    );
    assert_eq!(
        after_create["revision"].as_i64(),
        before["revision"].as_i64().map(|revision| revision + 1)
    );
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{}", after_create["revision"])]
    );
    let yaml = fixture
        .home()
        .join("workflows/rules")
        .join(format!("{PROBE}.yaml"));
    assert!(!yaml.exists());

    let mut list_item = detail.clone();
    let list_fields = list_item.as_object_mut().context("rule list item")?;
    list_fields.remove("match");
    list_fields.remove("warnings");
    list_fields.insert("has_template_update".into(), json!(false));
    for (uri, expected) in [
        (
            RULES,
            json!({
                "status": "success", "rules": [list_item], "count": 1,
                "enforcement_enabled": true, "aggregate_blocks": true
            }),
        ),
        (
            "/api/rules/groups",
            json!({"status": "success", "groups": ["synthetic-group"]}),
        ),
        (
            "/api/rules/tags",
            json!({"status": "success", "tags": ["user"]}),
        ),
        (DETAIL, json!({"status": "success", "rule": detail})),
    ] {
        let reply = fixture.send(Method::GET, uri, &Value::Null, None).await?;
        status(&reply, 200, uri);
        assert_eq!(reply.body, expected, "{uri}");
        assert_eq!(stored(&fixture).await?, after_create, "{uri}");
        assert_eq!(fixture.frames(), frames, "{uri}");
        assert!(revisions.through_fence().await?.is_empty(), "{uri}");
        assert!(!yaml.exists(), "{uri}");
    }

    let updated = fixture
        .send(Method::PUT, DETAIL, &json!({"description": "edited"}), None)
        .await?;
    status(&updated, 200, "update");
    detail["description"] = json!("edited");
    list_item["description"] = json!("edited");
    let mut update_item = detail.clone();
    let fields = update_item.as_object_mut().context("rule update item")?;
    for omitted in ["audience", "agent_scope", "project_id"] {
        fields.remove(omitted);
    }
    assert_eq!(
        updated.body,
        json!({"status": "success", "rule": update_item})
    );
    let after_update = expect_rule_write(
        &fixture,
        &mut revisions,
        &after_create,
        &[("description", json!("edited"))],
    )
    .await?;
    assert_eq!(fixture.frames(), frames);
    assert!(!yaml.exists());
    let registry = &fixture.registry;
    let caller = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: "2a400000-0000-4000-8000-000000000001".into(),
        }),
        ..ToolContext::default()
    };
    for (tool, args, expected) in [
        (
            "list_rules",
            json!({}),
            json!({"rules": [list_item], "count": 1}),
        ),
        ("get_rule", json!({"name": PROBE}), json!({"rule": detail})),
    ] {
        let answer = registry.call(SERVER, tool, caller.clone(), args).await?;
        assert_eq!(answer, expected, "{tool}");
        assert_eq!(stored(&fixture).await?, after_update, "{tool}");
        assert_eq!(fixture.frames(), frames, "{tool}");
        assert!(revisions.through_fence().await?.is_empty(), "{tool}");
        assert!(!yaml.exists(), "{tool}");
    }
    let answer = registry
        .call(
            SERVER,
            "toggle_rule",
            caller,
            json!({"name": PROBE, "enabled": false}),
        )
        .await?;
    detail["enabled"] = json!(false);
    assert_eq!(answer, json!({"rule": detail}));
    let after_mcp_toggle = expect_rule_write(
        &fixture,
        &mut revisions,
        &after_update,
        &[("enabled", json!(false)), ("enabled_pinned", json!(true))],
    )
    .await?;
    assert_eq!(fixture.frames(), frames);
    assert!(!yaml.exists());
    let toggled = fixture
        .send(Method::PUT, TOGGLE, &json!({"enabled": true}), None)
        .await?;
    status(&toggled, 200, "toggle");
    detail["enabled"] = json!(true);
    assert_eq!(toggled.body, json!({"status": "success", "rule": detail}));
    let after_toggle = expect_rule_write(
        &fixture,
        &mut revisions,
        &after_mcp_toggle,
        &[("enabled", json!(true))],
    )
    .await?;
    assert_eq!(fixture.frames(), frames);
    assert!(!yaml.exists());
    let bulk = fixture
        .send(
            Method::PUT,
            BULK,
            &json!({"source": "installed", "enabled": false}),
            None,
        )
        .await?;
    status(&bulk, 200, "bulk no-op");
    assert_eq!(
        bulk.body,
        json!({"status": "success", "count": 0, "failures": [], "partial": false})
    );
    assert_eq!(stored(&fixture).await?, after_toggle);
    assert_eq!(fixture.frames(), frames);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(!yaml.exists());
    let deleted = fixture
        .send(Method::DELETE, DETAIL, &Value::Null, None)
        .await?;
    status(&deleted, 200, "delete");
    assert_eq!(
        deleted.body,
        json!({
            "status": "success", "deleted": {"id": id.to_string(), "name": PROBE}
        })
    );
    let tombstone = stored(&fixture).await?["rules"][0]["deleted_at"].clone();
    assert!(tombstone.is_string());
    expect_rule_write(
        &fixture,
        &mut revisions,
        &after_toggle,
        &[("deleted_at", tombstone)],
    )
    .await?;
    assert_eq!(fixture.frames(), frames);
    assert!(!yaml.exists());
    assert_eq!(fixture.relays(), 0);
    Ok(())
}

async fn expect_rule_write(
    fixture: &Fixture,
    revisions: &mut super::rule2_support::RevisionWatch,
    before: &Value,
    fields: &[(&str, Value)],
) -> Result<Value> {
    let after = stored(fixture).await?;
    let mut expected = before.clone();
    let row = &mut expected["rules"][0];
    for (field, value) in fields {
        row[*field] = value.clone();
    }
    let updated = &after["rules"][0]["updated_at"];
    assert!(updated.is_string());
    row["updated_at"] = updated.clone();
    let next_revision = before["revision"].as_i64().context("rules revision")? + 1;
    expected["revision"] = json!(next_revision);
    assert_eq!(after, expected);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{next_revision}")]
    );
    Ok(after)
}

#[tokio::test]
async fn rule_mcp_mutations_relay_without_local_effects() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let yaml = fixture
        .home()
        .join("workflows/rules")
        .join(format!("{PROBE}.yaml"));
    let body = definition("synthetic-group");
    for (tool, args) in [
        ("create_rule", json!({"name": PROBE, "definition": body})),
        (
            "update_rule",
            json!({"name": PROBE, "description": "edited"}),
        ),
        ("delete_rule", json!({"name": PROBE})),
    ] {
        let path = format!("/api/mcp/{SERVER}/tools/{tool}");
        let result = fixture.send(Method::POST, &path, &args, None).await?;
        status(&result, 501, tool);
        assert_eq!(result.body, json!({"backend": "proxy"}), "{tool}");
        assert_eq!(stored(&fixture).await?, before, "{tool}");
        assert!(revisions.through_fence().await?.is_empty(), "{tool}");
        assert!(fixture.frames().is_empty(), "{tool}");
        assert!(!yaml.exists(), "{tool}");
    }
    assert_eq!(fixture.relays(), 3);
    Ok(())
}

#[tokio::test]
async fn rule_detail_returns_ordered_dry_run_warnings() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut body = definition("synthetic-group");
    body["when"] = json!("synthetic_runtime_flag");
    body["effects"][0]["when"] = json!("synthetic_effect_flag");
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let warnings = json!([
        {
            "field": "when",
            "code": "unresolved",
            "message": "Invalid expression: Runtime variable 'synthetic_runtime_flag' is unavailable",
        },
        {
            "field": "effects.0.when",
            "code": "unresolved",
            "message": "Invalid expression: Runtime variable 'synthetic_effect_flag' is unavailable",
        },
    ]);
    let created = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&created, 201, "warnings-only rule publishes");
    assert_eq!(created.body["rule"]["warnings"], warnings);
    let after = stored(&fixture).await?;
    let revision = before["revision"].as_i64().context("rules revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    let frames = fixture.frames();
    let detail = fixture
        .send(Method::GET, DETAIL, &Value::Null, None)
        .await?;
    status(&detail, 200, "read ordered warnings");
    assert_eq!(detail.body["rule"]["warnings"], warnings);
    assert_eq!(stored(&fixture).await?, after);
    assert_eq!(fixture.frames(), frames);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn rule_authored_pattern_accepts_the_configured_cap() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let mut body = definition("synthetic-group");
    let pattern = "a".repeat(2048);
    body["effects"][0]["reason"] =
        json!(format!("{{{{ '{pattern}' | regex_search('{pattern}') }}}}"));
    let before = stored(&fixture).await?;
    let created = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&created, 201, "pattern exactly at configured cap");
    assert_eq!(created.body["rule"]["warnings"], json!([]));
    let after = stored(&fixture).await?;
    assert_eq!(
        after["rules"][0]["definition_json"]["effects"],
        body["effects"]
    );
    let revision = before["revision"].as_i64().context("rules revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    Ok(())
}

#[tokio::test]
async fn authored_admission_reports_diagnostics_without_publishing() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let mut malformed = definition("synthetic-group");
    malformed["when"] = json!("assistant_response_matches_any(['('], regex=True)");
    malformed["effects"][0]["reason"] = json!(format!(
        "{{{{ 'a' | regex_search('{}') }}}}",
        "a".repeat(2049)
    ));
    let before = stored(&fixture).await?;
    let create = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": malformed}),
            None,
        )
        .await?;
    status(
        &create,
        400,
        "create validates the syntax before the configured cap",
    );
    let detail = create.body["detail"]
        .as_str()
        .context("create diagnostic")?;
    assert!(detail.contains("when"), "{detail}");
    assert!(detail.contains("both regex engines"), "{detail}");
    assert!(!detail.contains("2048"), "{detail}");
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    seed(
        &fixture,
        PROBE,
        None,
        false,
        "synthetic-group",
        &definition("synthetic-group"),
    )
    .await?;
    let before = stored(&fixture).await?;
    let update = fixture
        .send(Method::PUT, DETAIL, &json!({"definition": malformed}), None)
        .await?;
    status(
        &update,
        400,
        "update checks the incoming-body cap before dry run",
    );
    let detail = update.body["detail"]
        .as_str()
        .context("update diagnostic")?;
    assert_eq!(
        detail,
        format!(
            "Definition '{PROBE}' field 'effects[0].reason': regex length 2049 exceeds configured cap 2048"
        )
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());
    Ok(())
}

#[tokio::test]
async fn reserved_rule_writes_and_rollback_are_atomic() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    seed(
        &fixture,
        PROBE,
        None,
        true,
        "synthetic-group",
        &definition("synthetic-group"),
    )
    .await?;
    let before = stored(&fixture).await?;
    let refused = fixture
        .send(
            Method::POST,
            RULES,
            &json!({
                "name": "synthetic-registry-reserved", "definition": reserved_definition(),
            }),
            None,
        )
        .await?;
    status(&refused, 400, "reserved-variable authoring");
    assert_eq!(refused.body["detail"], RESERVED_WRITER);
    assert_eq!(stored(&fixture).await?, before);
    assert!(fixture.frames().is_empty());
    assert!(revisions.through_fence().await?.is_empty());

    fixture
        .install_failure_fixture(
            "ALTER TABLE rule_definitions ADD CONSTRAINT fixture_rollback \
         CHECK (description IS DISTINCT FROM 'fixture-rollback')",
        )
        .await?;
    let refused = fixture
        .send(
            Method::PUT,
            DETAIL,
            &json!({"description": "fixture-rollback"}),
            None,
        )
        .await?;
    status(
        &refused,
        500,
        "failed write rolls back the row and revision",
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(fixture.frames().is_empty());
    assert!(revisions.through_fence().await?.is_empty());
    let allowed = fixture
        .send(
            Method::PUT,
            DETAIL,
            &json!({"description": "committed"}),
            None,
        )
        .await?;
    status(&allowed, 200, "valid write commits");
    let after = stored(&fixture).await?;
    assert_eq!(after["rules"][0]["description"], "committed");
    assert_eq!(
        after["revision"].as_i64(),
        before["revision"].as_i64().map(|revision| revision + 1)
    );
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{}", after["revision"])]
    );

    let race_name = "synthetic-registry-race";
    let body = json!({"name": race_name, "definition": definition("synthetic-group")});
    let (first, second) = tokio::join!(
        fixture.send(Method::POST, RULES, &body, None),
        fixture.send(Method::POST, RULES, &body, None),
    );
    let mut outcomes = [first?.status, second?.status];
    outcomes.sort_unstable();
    assert_eq!(outcomes, [201, 409]);
    let raced = stored(&fixture).await?;
    let rows = raced["rules"].as_array().context("stored rule array")?;
    assert_eq!(
        rows.iter().filter(|row| row["name"] == race_name).count(),
        1
    );
    assert_eq!(
        raced["revision"].as_i64(),
        after["revision"].as_i64().map(|revision| revision + 1)
    );
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{}", raced["revision"])]
    );
    Ok(())
}

#[tokio::test]
async fn stored_reserved_writer_mutations_require_the_http_operator() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    seed(
        &fixture,
        PROBE,
        None,
        true,
        "synthetic-group",
        &reserved_definition(),
    )
    .await?;
    let before = stored(&fixture).await?;
    let id = before["rules"][0]["id"].clone();
    let verbs = [
        (Method::PUT, DETAIL, json!({"description": "operator edit"})),
        (Method::PUT, TOGGLE, json!({"enabled": false})),
        (
            Method::PUT,
            BULK,
            json!({"enabled": true, "source": "installed"}),
        ),
        (Method::DELETE, DETAIL, Value::Null),
    ];
    for (method, path, body) in &verbs {
        let refusal = fixture.send_agent(method.clone(), path, body).await?;
        status(&refusal, 401, path);
        assert!(
            refusal.body.to_string().contains("route_not_permitted"),
            "{path}: {}",
            refusal.body
        );
        assert_eq!(stored(&fixture).await?, before, "{path}");
        assert!(revisions.through_fence().await?.is_empty(), "{path}");
    }
    let updated = fixture
        .send(verbs[0].0.clone(), DETAIL, &verbs[0].2, None)
        .await?;
    status(
        &updated,
        200,
        "verified HTTP operator updates stored writer",
    );
    assert_eq!(updated.body["rule"]["id"], id);
    assert_eq!(updated.body["rule"]["description"], "operator edit");
    let after_update = expect_rule_write(
        &fixture,
        &mut revisions,
        &before,
        &[("description", json!("operator edit"))],
    )
    .await?;
    expect_reserved_mcp_toggle(&fixture).await;
    assert_eq!(stored(&fixture).await?, after_update);
    assert!(revisions.through_fence().await?.is_empty());
    let toggled = fixture
        .send(verbs[1].0.clone(), TOGGLE, &verbs[1].2, None)
        .await?;
    status(
        &toggled,
        200,
        "verified HTTP operator toggles stored writer",
    );
    assert_eq!(toggled.body["rule"]["id"], id);
    assert_eq!(toggled.body["rule"]["enabled"], false);
    let after_toggle = expect_rule_write(
        &fixture,
        &mut revisions,
        &after_update,
        &[("enabled", json!(false)), ("enabled_pinned", json!(true))],
    )
    .await?;
    let bulk = fixture
        .send(verbs[2].0.clone(), BULK, &verbs[2].2, None)
        .await?;
    status(
        &bulk,
        200,
        "verified HTTP operator bulk-toggles stored writer",
    );
    assert_eq!(
        bulk.body,
        json!({"status": "success", "count": 1, "failures": [], "partial": false})
    );
    let after_bulk = expect_rule_write(
        &fixture,
        &mut revisions,
        &after_toggle,
        &[("enabled", json!(true))],
    )
    .await?;
    let deleted = fixture
        .send(verbs[3].0.clone(), DETAIL, &verbs[3].2, None)
        .await?;
    status(
        &deleted,
        200,
        "verified HTTP operator deletes stored writer",
    );
    assert_eq!(
        deleted.body,
        json!({
            "status": "success", "deleted": {"id": id, "name": PROBE}
        })
    );
    let tombstone = stored(&fixture).await?["rules"][0]["deleted_at"].clone();
    assert!(tombstone.is_string());
    expect_rule_write(
        &fixture,
        &mut revisions,
        &after_bulk,
        &[("deleted_at", tombstone)],
    )
    .await?;
    assert!(fixture.frames().is_empty());
    assert_eq!(fixture.relays(), 0);
    Ok(())
}

async fn blocked_by(observer: &Client, blocker: i32) -> Result<i32> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(row) = observer
                .query_opt(
                    "SELECT pid FROM pg_stat_activity \
                 WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid))",
                    &[&blocker],
                )
                .await?
            {
                return Ok(row.get(0));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("no rule transaction waiting on backend {blocker}"))?
}

#[tokio::test]
async fn reserved_writer_race_checks_the_fresh_locked_row() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    seed(
        &fixture,
        PROBE,
        None,
        true,
        "synthetic-group",
        &definition("synthetic-group"),
    )
    .await?;
    let read = fixture
        .send(Method::GET, DETAIL, &Value::Null, None)
        .await?;
    status(&read, 200, "native rule registry is mounted for the race");
    fixture.install_failure_fixture(
        "CREATE FUNCTION rule2_wait_for_release() RETURNS trigger LANGUAGE plpgsql AS $$\n\
         BEGIN PERFORM pg_advisory_xact_lock(26021023); RETURN NEW; END; $$;\n\
         CREATE TRIGGER rule2_wait_for_release BEFORE UPDATE OF definition_json ON rule_definitions\n\
         FOR EACH ROW EXECUTE FUNCTION rule2_wait_for_release();",
    ).await?;
    let before = stored(&fixture).await?;
    let mut lock_client = fixture.pool.get().await?;
    let observer = fixture.pool.get().await?;
    let lock = lock_client.transaction().await?;
    lock.query_one("SELECT pg_advisory_xact_lock(26021023)", &[])
        .await?;
    let locker: i32 = lock.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
    let (begin_tool, tool_may_start) = oneshot::channel();
    let body = reserved_definition();
    let request = json!({"definition": body});

    tokio::try_join!(
        async {
            let reply = fixture.send(Method::PUT, DETAIL, &request, None).await?;
            status(&reply, 200, "operator publishes the reserved writer");
            Ok::<(), anyhow::Error>(())
        },
        async {
            tool_may_start.await?;
            expect_reserved_mcp_toggle(&fixture).await;
            Ok(())
        },
        async {
            let writer = blocked_by(&observer, locker).await?;
            begin_tool
                .send(())
                .map_err(|()| anyhow::anyhow!("MCP toggle was cancelled"))?;
            let _reader = blocked_by(&observer, writer).await?;
            lock.commit().await?;
            Ok(())
        }
    )?;

    let after = stored(&fixture).await?;
    assert_eq!(
        after["rules"][0]["definition_json"]["effects"],
        body["effects"]
    );
    assert_eq!(after["rules"][0]["enabled"], true);
    assert_eq!(after["rules"][0]["enabled_pinned"], false);
    let revision = before["revision"].as_i64().context("initial revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    assert!(fixture.frames().is_empty());
    Ok(())
}

#[tokio::test]
async fn bulk_toggle_hides_database_exception() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    for name in [PROBE, "synthetic-registry-control"] {
        seed(
            &fixture,
            name,
            None,
            true,
            "synthetic-group",
            &definition("synthetic-group"),
        )
        .await?;
    }
    let before = stored(&fixture).await?;
    let rows = before["rules"].as_array().context("seeded rule rows")?;
    let failed_row = rows
        .iter()
        .find(|row| row["name"] == PROBE)
        .context("failed row")?;
    fixture
        .install_failure_fixture(
            "CREATE FUNCTION fixture_toggle_failure() RETURNS trigger LANGUAGE plpgsql AS $$\n\
         BEGIN RAISE EXCEPTION 'fixture database failure detail'; END; $$;\n\
         CREATE TRIGGER fixture_toggle_failure BEFORE UPDATE OF enabled ON rule_definitions\n\
         FOR EACH ROW WHEN (OLD.name = 'synthetic-registry-probe')\n\
         EXECUTE FUNCTION fixture_toggle_failure();",
        )
        .await?;
    let reply = fixture
        .send(
            Method::PUT,
            BULK,
            &json!({"source": "installed", "enabled": false}),
            None,
        )
        .await?;
    status(&reply, 200, "partial bulk toggle");
    assert_eq!(reply.body["status"], "success");
    assert_eq!(reply.body["count"], 1);
    assert_eq!(reply.body["partial"], true);
    let failures = reply.body["failures"]
        .as_array()
        .context("per-item failures")?;
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0],
        json!({
            "rule_id": failed_row["id"],
            "rule_name": PROBE,
            "source": "installed",
            "error": "operation failed",
        })
    );
    assert!(!reply.body.to_string().contains(SENTINEL));
    let after = stored(&fixture).await?;
    let rows = after["rules"]
        .as_array()
        .context("rules after bulk toggle")?;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter().find(|row| row["name"] == PROBE),
        Some(failed_row)
    );
    let committed = rows
        .iter()
        .find(|row| row["name"] != PROBE)
        .context("committed row")?;
    assert_eq!(committed["enabled"], false);
    assert_eq!(committed["enabled_pinned"], true);
    let revision = before["revision"].as_i64().context("initial revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    assert!(fixture.frames().is_empty());
    Ok(())
}

async fn invalid_rule(enabled: bool) -> Result<Fixture> {
    let fixture = Fixture::open().await?;
    let mut invalid = definition("synthetic-group");
    invalid["when"] = json!("True and (");
    seed(&fixture, PROBE, None, enabled, "synthetic-group", &invalid).await?;
    Ok(fixture)
}

#[tokio::test]
async fn invalid_rule_can_be_disabled() -> Result<()> {
    let fixture = invalid_rule(true).await?;
    let mut revisions = fixture.watch_revisions().await?;
    for uri in [DETAIL, TOGGLE] {
        fixture.pool.get().await?.execute(
            "UPDATE rule_definitions SET enabled = true, enabled_pinned = false WHERE name = $1", &[&PROBE],
        ).await?;
        let before = stored(&fixture).await?;
        let reply = fixture
            .send(Method::PUT, uri, &json!({"enabled": false}), None)
            .await?;
        status(&reply, 200, uri);
        let after = stored(&fixture).await?;
        assert_eq!(after["rules"][0]["enabled"], false);
        assert_eq!(after["rules"][0]["enabled_pinned"], true);
        assert_eq!(
            after["rules"][0]["definition_json"],
            before["rules"][0]["definition_json"]
        );
        assert_eq!(
            after["revision"].as_i64(),
            before["revision"].as_i64().map(|revision| revision + 1)
        );
        assert_ne!(
            after["rules"][0]["updated_at"],
            before["rules"][0]["updated_at"]
        );
        assert_eq!(
            revisions.through_fence().await?,
            [format!("rules:{}", after["revision"])]
        );
    }
    Ok(())
}

#[tokio::test]
async fn invalid_rule_cannot_be_enabled() -> Result<()> {
    let fixture = invalid_rule(false).await?;
    let before = stored(&fixture).await?;
    for (uri, body) in [
        (DETAIL, json!({"enabled": true})),
        (TOGGLE, json!({"enabled": true})),
        (DETAIL, json!({"name": "synthetic-renamed-rule"})),
        (
            DETAIL,
            json!({"definition": before["rules"][0]["definition_json"]}),
        ),
    ] {
        let reply = fixture.send(Method::PUT, uri, &body, None).await?;
        status(&reply, 400, uri);
        assert!(
            reply.body["detail"]
                .as_str()
                .context("invalid rule diagnostic")?
                .contains("when")
        );
        assert_eq!(stored(&fixture).await?, before);
    }
    Ok(())
}

#[tokio::test]
async fn regex_extraction_parser_failures_follow_field_use() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    for (label, field, source, path, reason) in [
        (
            "expression syntax",
            "/when",
            "assistant_response_matches_any(, regex=True)",
            "when",
            "syntax",
        ),
        (
            "expression tokenization",
            "/when",
            "assistant_response_matches_any(",
            "when",
            "token",
        ),
        (
            "template syntax",
            "/effects/0/reason",
            "{{ 'x' | regex_search( }}",
            "effects.0.reason",
            "template",
        ),
        (
            "verbose regex",
            "/effects/0/reason",
            "{{ 'x' | regex_search('(?x) x') }}",
            "effects.0.reason",
            "verbose",
        ),
    ] {
        let mut candidate = definition("synthetic-group");
        *candidate
            .pointer_mut(field)
            .context("fixture target field")? = json!(source);
        let reply = fixture
            .send(
                Method::POST,
                RULES,
                &json!({"name": PROBE, "definition": candidate}),
                None,
            )
            .await?;
        status(&reply, 400, label);
        let diagnostic = reply.body["detail"].as_str().context("parser diagnostic")?;
        assert!(diagnostic.contains(path), "{label}: {diagnostic}");
        assert!(
            diagnostic.to_ascii_lowercase().contains(reason),
            "{label}: {diagnostic}"
        );
        assert_eq!(stored(&fixture).await?, before);
        assert!(revisions.through_fence().await?.is_empty());
        assert!(fixture.frames().is_empty());
    }

    let mut opaque = definition("synthetic-group");
    opaque["event"] = json!("before_tool");
    opaque["match"] = json!({"synthetic_extension": "assistant_response_matches_any("});
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": opaque}),
            None,
        )
        .await?;
    status(&reply, 400, "unproved executable source refuses");
    let diagnostic = reply.body["detail"]
        .as_str()
        .context("unproved field diagnostic")?;
    assert!(
        diagnostic.contains("match.synthetic_extension"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.to_ascii_lowercase().contains("inert"),
        "{diagnostic}"
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    let mut closure = definition("synthetic-group");
    closure["attestation_shape"] = json!({
        "kinds": ["synthetic-evidence"],
        "result": "approved",
        "applies_when": "synthetic_unknown_helper(task)",
    });
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": closure}),
            None,
        )
        .await?;
    status(
        &reply,
        400,
        "invalid closure applicability expression refuses",
    );
    let diagnostic = reply.body["detail"]
        .as_str()
        .context("applicability diagnostic")?;
    assert!(diagnostic.contains("applies_when"), "{diagnostic}");
    assert!(
        diagnostic.contains("synthetic_unknown_helper"),
        "{diagnostic}"
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    let mut inert = definition("synthetic-group");
    inert["description"] = json!("{{ 'x' | regex_search( }}");
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": inert}),
            None,
        )
        .await?;
    status(&reply, 201, "inert metadata");
    assert_eq!(reply.body["rule"]["warnings"], json!([]));
    Ok(())
}

#[tokio::test]
async fn rule_authored_extraction_depth_accepts_6000_and_refuses_6001() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let mut body = definition("synthetic-group");
    body["event"] = json!("before_tool");
    // The comment sends the candidate through source extraction without adding AST depth.
    body["match"] = json!({
        "synthetic_extension": format!("{}1 # assistant_response_matches_any", "-".repeat(6001))
    });
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 400, "first depth refused");
    let diagnostic = reply.body["detail"].as_str().context("depth diagnostic")?;
    assert!(
        diagnostic.contains("match.synthetic_extension"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.to_ascii_lowercase().contains("depth"),
        "{diagnostic}"
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert!(fixture.frames().is_empty());

    body["match"]["synthetic_extension"] = json!(format!(
        "{}1 # assistant_response_matches_any",
        "-".repeat(6000)
    ));
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 201, "last depth reaches analysis");
    assert_eq!(reply.body["rule"]["warnings"], json!([]));
    let after = stored(&fixture).await?;
    assert_eq!(after["rules"][0]["definition_json"]["match"], body["match"]);
    let revision = before["revision"].as_i64().context("initial revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    Ok(())
}

#[tokio::test]
async fn authored_resource_failures_refuse_without_publication() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let yaml = fixture
        .home()
        .join("workflows/rules")
        .join(format!("{PROBE}.yaml"));
    for (field, path, source, reason) in [
        (
            "/when",
            "when",
            "assistant_response_matches_any(['a'], regex=True)",
            "resource",
        ),
        (
            "/effects/0/reason",
            "effects.0.reason",
            r"{{ 'aa' | regex_search('(a)\\1') }}",
            "pattern search exceeded the backtracking limit",
        ),
    ] {
        // The isolated harness selects the dependency outcome for this case before admission.
        let mut body = definition("synthetic-group");
        *body.pointer_mut(field).context("case field")? = json!(source);
        let reply = fixture
            .send(
                Method::POST,
                RULES,
                &json!({"name": PROBE, "definition": body}),
                None,
            )
            .await?;
        status(&reply, 400, reason);
        let diagnostic = reply.body["detail"]
            .as_str()
            .context("resource diagnostic")?;
        assert!(diagnostic.contains(path), "{diagnostic}");
        assert!(
            diagnostic.to_ascii_lowercase().contains(reason),
            "{diagnostic}"
        );
        assert_eq!(stored(&fixture).await?, before);
        assert!(revisions.through_fence().await?.is_empty());
        assert!(fixture.frames().is_empty());
        assert!(!yaml.exists());
    }
    Ok(())
}

#[tokio::test]
async fn rule_authored_regex_accepts_a_compatible_fallback() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut body = definition("synthetic-group");
    body["effects"][0]["reason"] = json!(r"{{ 'aa' | regex_search('(a)\\1') }}");
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let reply = fixture
        .send(
            Method::POST,
            RULES,
            &json!({"name": PROBE, "definition": body}),
            None,
        )
        .await?;
    status(&reply, 201, "compatible fallback publishes");
    assert_eq!(reply.body["rule"]["warnings"], json!([]));
    let after = stored(&fixture).await?;
    assert_eq!(
        after["rules"][0]["definition_json"]["effects"],
        body["effects"]
    );
    let revision = before["revision"].as_i64().context("initial revision")? + 1;
    assert_eq!(after["revision"], revision);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("rules:{revision}")]
    );
    Ok(())
}

#[tokio::test]
async fn rules_browser_lists_filter_and_detail_keep_global() -> Result<()> {
    let fixture = Fixture::open().await?;
    for (name, project, group) in [
        (PROBE, None, "visible-global"),
        (PROBE, Some(CLAIM), "visible-project"),
        ("synthetic-global-fallback", None, "visible-global"),
        (
            "synthetic-foreign-sentinel",
            Some(FOREIGN),
            "foreign-sentinel",
        ),
    ] {
        seed(&fixture, name, project, true, group, &definition(group)).await?;
    }
    let cookie = fixture.confined_cookie(&CLAIM.to_string());
    for suffix in ["".to_owned(), format!("?project_id={CLAIM}")] {
        for (uri, field) in [
            (RULES, "rules"),
            ("/api/rules/groups", "groups"),
            ("/api/rules/tags", "tags"),
        ] {
            let reply = fixture
                .send(
                    Method::GET,
                    &format!("{uri}{suffix}"),
                    &Value::Null,
                    Some(&cookie),
                )
                .await?;
            status(&reply, 200, uri);
            let scope = &reply.body[field];
            assert!(
                scope.to_string().contains("visible-global"),
                "{uri}: {scope}"
            );
            assert!(
                scope.to_string().contains("visible-project"),
                "{uri}: {scope}"
            );
            assert!(
                !scope.to_string().contains("foreign-sentinel"),
                "{uri}: {scope}"
            );
        }
    }
    for (uri, group) in [
        (DETAIL.to_owned(), "visible-global"),
        (format!("{DETAIL}?project_id={CLAIM}"), "visible-project"),
        (
            format!("/api/rules/synthetic-global-fallback?project_id={CLAIM}"),
            "visible-global",
        ),
    ] {
        let reply = fixture
            .send(Method::GET, &uri, &Value::Null, Some(&cookie))
            .await?;
        status(&reply, 200, &uri);
        assert_eq!(reply.body["rule"]["group"], group);
    }
    let reply = fixture
        .send(
            Method::GET,
            &format!("{DETAIL}?project_id={FOREIGN}"),
            &Value::Null,
            Some(&cookie),
        )
        .await?;
    status(&reply, 403, "foreign selector");
    assert!(reply.body.to_string().contains("Browser project mismatch"));
    assert_eq!(fixture.relays(), 0);
    Ok(())
}

#[tokio::test]
async fn rules_browser_write_and_mcp_rows_refuse_at_door() -> Result<()> {
    let fixture = Fixture::open().await?;
    let cookie = fixture.confined_cookie(&CLAIM.to_string());
    let before = stored(&fixture).await?;
    for (method, uri) in [
        (Method::POST, RULES),
        (Method::PUT, DETAIL),
        (Method::PUT, TOGGLE),
        (Method::PUT, BULK),
        (Method::DELETE, DETAIL),
    ] {
        let reply = fixture.send(method, uri, &json!({}), Some(&cookie)).await?;
        status(&reply, 403, uri);
        assert!(reply.body.to_string().contains("browser_authority_refused"));
    }
    for name in [
        "create_rule",
        "delete_rule",
        "get_rule",
        "list_rules",
        "toggle_rule",
        "update_rule",
    ] {
        let uri = format!("/api/mcp/gobby-workflows/tools/{name}");
        let reply = fixture
            .send(Method::POST, &uri, &json!({}), Some(&cookie))
            .await?;
        status(&reply, 403, name);
        assert!(reply.body.to_string().contains("browser_authority_refused"));
    }
    assert_eq!(fixture.relays(), 0);
    assert_eq!(stored(&fixture).await?, before);
    Ok(())
}
