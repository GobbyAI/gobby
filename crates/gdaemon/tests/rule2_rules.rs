//! Registry contracts driven through the production front door with isolated state.

use anyhow::{Context, Result};
use axum::http::Method;
use gobby_core::mcp::{ToolCaller, ToolContext};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "rule2/support.rs"]
mod support;

use support::{Fixture, Reply};

const RULES: &str = "/api/rules";
const PROBE: &str = "synthetic-registry-probe";
const DETAIL: &str = "/api/rules/synthetic-registry-probe";
const TOGGLE: &str = "/api/rules/synthetic-registry-probe/toggle";
const BULK: &str = "/api/rules/bulk-toggle";
const CLAIM: Uuid = Uuid::from_u128(0x2a400000000040008000000000000101);
const FOREIGN: Uuid = Uuid::from_u128(0x2a400000000040008000000000000102);
const SENTINEL: &str = "fixture database failure detail";
const SERVER: &str = "gobby-workflows";

fn definition(group: &str) -> Value {
    json!({
        "event": "task_close",
        "group": group,
        "when": "False",
        "effects": [{"type": "block", "reason": "synthetic"}]
    })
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

    for (uri, field, expected) in [
        (RULES, "count", json!(1)),
        ("/api/rules/groups", "groups", json!(["synthetic-group"])),
        ("/api/rules/tags", "tags", json!(["user"])),
        (DETAIL, "rule", create.body["rule"].clone()),
    ] {
        let reply = fixture.send(Method::GET, uri, &Value::Null, None).await?;
        status(&reply, 200, uri);
        assert_eq!(reply.body["status"], "success");
        assert_eq!(reply.body[field], expected, "{uri}");
    }

    let updated = fixture
        .send(Method::PUT, DETAIL, &json!({"description": "edited"}), None)
        .await?;
    status(&updated, 200, "update");
    assert_eq!(updated.body["rule"]["description"], "edited");
    let registry = &fixture.registry;
    let caller = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: "2a400000-0000-4000-8000-000000000001".into(),
        }),
        ..ToolContext::default()
    };
    for (tool, args) in [
        ("list_rules", json!({})),
        ("get_rule", json!({"name": PROBE})),
    ] {
        let answer = registry.call(SERVER, tool, caller.clone(), args).await?;
        assert!(answer.to_string().contains(PROBE), "{tool}: {answer}");
    }
    let answer = registry
        .call(
            SERVER,
            "toggle_rule",
            caller,
            json!({"name": PROBE, "enabled": false}),
        )
        .await?;
    assert_eq!(answer["rule"]["enabled"], false);
    let toggled = fixture
        .send(Method::PUT, TOGGLE, &json!({"enabled": false}), None)
        .await?;
    status(&toggled, 200, "toggle");
    assert_eq!(toggled.body["rule"]["enabled"], false);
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
    let deleted = fixture
        .send(Method::DELETE, DETAIL, &Value::Null, None)
        .await?;
    status(&deleted, 200, "delete");
    assert!(!stored(&fixture).await?["rules"][0]["deleted_at"].is_null());
    assert_eq!(fixture.relays(), 0);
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
        assert_eq!(result.body, json!({"backend": "proxy"}), "{tool}");
    }
    assert_eq!(fixture.relays(), 3);
    Ok(())
}

#[tokio::test]
async fn authored_admission_reports_diagnostics_without_publishing() -> Result<()> {
    let fixture = Fixture::open().await?;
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
    assert!(
        create.body["detail"]
            .as_str()
            .context("create diagnostic")?
            .contains("when")
    );
    assert_eq!(stored(&fixture).await?, before);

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
    assert!(
        update.body["detail"]
            .as_str()
            .context("update diagnostic")?
            .contains("2048")
    );
    assert_eq!(stored(&fixture).await?, before);
    Ok(())
}

#[tokio::test]
async fn reserved_rule_writes_and_rollback_are_atomic() -> Result<()> {
    let fixture = Fixture::open().await?;
    let mut revisions = fixture.watch_revisions().await?;
    let original = definition("synthetic-group");
    seed(&fixture, PROBE, None, true, "synthetic-group", &original).await?;
    let before = stored(&fixture).await?;
    let mut reserved = original;
    reserved["effects"] =
        json!([{"type": "set_variable", "variable": "_agent_type", "value": "synthetic"}]);
    let refused = fixture
        .send(
            Method::POST,
            RULES,
            &json!({
                "name": "synthetic-registry-reserved", "definition": reserved,
            }),
            None,
        )
        .await?;
    status(&refused, 400, "reserved-variable authoring");
    assert_eq!(
        refused.body["detail"],
        "Rule effects cannot write reserved workflow variable '_agent_type'"
    );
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
async fn bulk_toggle_hides_database_exception() -> Result<()> {
    let fixture = Fixture::open().await?;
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
    assert_eq!(failures[0]["rule_name"], PROBE);
    assert_eq!(failures[0]["source"], "installed");
    assert_eq!(failures[0]["error"], "operation failed");
    assert!(!reply.body.to_string().contains(SENTINEL));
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
    let before = stored(&fixture).await?;
    for (label, field, source) in [
        (
            "expression syntax",
            "/when",
            "assistant_response_matches_any(, regex=True)",
        ),
        (
            "expression tokenization",
            "/when",
            "assistant_response_matches_any(",
        ),
        (
            "template syntax",
            "/effects/0/reason",
            "{{ 'x' | regex_search( }}",
        ),
        (
            "verbose regex",
            "/effects/0/reason",
            "{{ 'x' | regex_search('(?x) x') }}",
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
        let expected = if label == "verbose regex" {
            "verbose"
        } else {
            field.rsplit('/').next().unwrap_or(field)
        };
        assert!(diagnostic.contains(expected), "{label}: {diagnostic}");
        assert_eq!(stored(&fixture).await?, before);
    }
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
