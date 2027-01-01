//! Variable default contracts over the existing rules family and workflow tools.
#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::Method;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_templates::rule_digest::compute_definition_hash;
use gobby_templates::sync::variables::EmbeddedVariableTemplate;
use gobby_workflows::registry::variable_test_support::{
    delete_variable, list_variable_definitions, restore_variable, toggle_variable,
};
use serde_json::{Value, json};
use tokio::runtime::Builder;
use uuid::Uuid;

use super::rule2_support::{Fixture, Reply, delay_first_file_effect, delayed_file_runtime};

const VARIABLES: &str = "/api/variables";
const TOOLS: &str = "/api/mcp/gobby-workflows/tools";
const SERVER: &str = "gobby-workflows";
const NAME: &str = "synthetic_rule2_variable";
const TEMPLATE: &str = "synthetic_rule2_template";
const NULL_TEMPLATE: &str = "synthetic_rule2_null_template";
const CLAIM: Uuid = Uuid::from_u128(0x2a400000000040008000000000000101);
const FOREIGN: Uuid = Uuid::from_u128(0x2a400000000040008000000000000102);
const RESERVED: [&str; 10] = [
    "_agent_type",
    "enforce_example",
    "task_edited_checkout_hashes",
    "task_edited_checkout_times",
    "task_live_edit_starts",
    "task_edited_file_times",
    "task_edited_file_checkouts_history",
    "task_edited_file_checkouts_history_started_at",
    "session_edited_files",
    "task_edited_files",
];

async fn seed(
    fixture: &Fixture,
    name: &str,
    project: Option<Uuid>,
    value: &Value,
    source: &str,
    deleted: bool,
) -> Result<Uuid> {
    let connection = fixture.pool.get().await?;
    if let Some(project) = project {
        connection
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
                &[&project, &project.to_string()],
            )
            .await?;
    }
    let row = connection
        .query_one(
            "INSERT INTO session_variable_defaults \
             (id, name, project_id, default_value, description, tags, source, deleted_at) \
             VALUES (gen_random_uuid(), $1, $2, $3, 'Synthetic default.', $4, $5, \
                     CASE WHEN $6 THEN now() ELSE NULL END) RETURNING id",
            &[
                &name,
                &project,
                &value,
                &json!(["synthetic"]),
                &source,
                &deleted,
            ],
        )
        .await?;
    Ok(row.get(0))
}

async fn stored(fixture: &Fixture) -> Result<Value> {
    let connection = fixture.pool.get().await?;
    let row = connection
        .query_one(
            "SELECT jsonb_build_object( \
                'revision', (SELECT revision FROM definition_revisions WHERE domain = 'variables'), \
                'rows', coalesce((SELECT jsonb_agg(to_jsonb(v) ORDER BY v.name, v.id) \
                    FROM session_variable_defaults v), '[]'::jsonb))",
            &[],
        )
        .await?;
    Ok(row.get(0))
}

fn assert_status(reply: &Reply, expected: u16, operation: &str) {
    assert_eq!(reply.status, expected, "{operation}: {}", reply.body);
}

fn operator() -> ToolContext {
    ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: "2a400000-0000-4000-8000-000000000001".into(),
        }),
        ..ToolContext::default()
    }
}

// Only the entry switches to the isolated native update in green 4. The S10
// front-door control below continues to relay.
async fn update_in_isolation(fixture: &Fixture, selector: &str, body: &Value) -> Result<Reply> {
    let (status, body) = gobby_workflows::registry::variable_test_support::update_variable(
        &fixture.pool,
        selector,
        body.clone(),
    )
    .await;
    Ok(Reply {
        status,
        raw: body.to_string().into_bytes(),
        body,
    })
}

// Only the entry switches to the isolated store in green 4. The S16 tool route
// continues to relay, including when their file exports are requested.
async fn create_in_isolation(fixture: &Fixture, name: &str, value: &Value) -> Result<Reply> {
    let (status, body) = gobby_workflows::registry::variable_test_support::replace_variable(
        &fixture.pool,
        name,
        value,
    )
    .await;
    Ok(Reply {
        status,
        raw: body.to_string().into_bytes(),
        body,
    })
}

fn synthetic_template(name: &str) -> Option<EmbeddedVariableTemplate> {
    let (default_value, description) = match name {
        TEMPLATE => (
            json!({"default": [1, true]}),
            Some("Synthetic template description.".to_owned()),
        ),
        NULL_TEMPLATE => (Value::Null, None),
        _ => return None,
    };
    let mut body = json!({"variable": name, "value": default_value});
    if let Some(description) = &description {
        body["description"] = json!(description);
    }
    let definition_hash = compute_definition_hash(&body.to_string()).expect("synthetic JSON");
    Some(EmbeddedVariableTemplate {
        default_value,
        description,
        definition_hash,
    })
}

#[tokio::test]
async fn variable_restore_writes_only_template_value_and_description() -> Result<()> {
    let fixture = Fixture::open().await?;
    let template = synthetic_template(TEMPLATE).context("synthetic template")?;
    let id = seed(&fixture, TEMPLATE, None, &json!(47), "custom", false)
        .await?
        .to_string();
    let shadow = seed(&fixture, &id, None, &json!(22), "custom", false)
        .await?
        .to_string();
    let connection = fixture.pool.get().await?;
    connection
        .execute(
            "UPDATE session_variable_defaults SET enabled = false, enabled_pinned = true
             WHERE id = $1::text::uuid",
            &[&id],
        )
        .await?;
    let mut revisions = fixture.watch_revisions().await?;
    let before = stored(&fixture).await?;
    let (status, body) = restore_variable(&fixture.pool, &id, synthetic_template).await;
    assert_eq!(status, 200, "restore by id: {body}");
    assert_eq!(body["status"], "success");
    assert_eq!(body["variable"]["id"], id);
    assert_eq!(body["variable"]["value"], template.default_value);
    assert_eq!(body["variable"]["description"], json!(template.description));

    let after = stored(&fixture).await?;
    let mut expected_rows = before["rows"].clone();
    let updated = after["rows"]
        .as_array()
        .context("stored rows")?
        .iter()
        .find(|row| row["id"] == id)
        .context("restored row")?;
    let expected = expected_rows
        .as_array_mut()
        .context("original rows")?
        .iter_mut()
        .find(|row| row["id"] == id)
        .context("original row")?;
    expected["default_value"] = template.default_value;
    expected["description"] = json!(template.description);
    expected["updated_at"] = updated["updated_at"].clone();
    assert_eq!(after["rows"], expected_rows);
    let revision = after["revision"].as_i64().context("variables revision")?;
    assert_eq!(
        revision,
        before["revision"].as_i64().unwrap_or_default() + 1
    );
    assert_eq!(
        revisions.through_fence().await?,
        [format!("variables:{revision}")]
    );

    let (status, body) = restore_variable(&fixture.pool, &shadow, synthetic_template).await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        json!({"detail": format!("No bundled template found for '{id}'")})
    );
    let (status, body) = restore_variable(&fixture.pool, NAME, synthetic_template).await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        json!({"detail": format!("Session variable default {NAME} not found")})
    );
    assert_eq!(stored(&fixture).await?, after);
    assert!(revisions.through_fence().await?.is_empty());

    let null_id = seed(&fixture, NULL_TEMPLATE, None, &json!(7), "installed", false).await?;
    let (status, body) = restore_variable(&fixture.pool, NULL_TEMPLATE, synthetic_template).await;
    assert_eq!(status, 200, "restore by name: {body}");
    assert_eq!(body["variable"]["id"], null_id.to_string());
    assert_eq!(body["variable"]["value"], Value::Null);
    assert_eq!(body["variable"]["description"], Value::Null);
    let (value_is_null, description_is_null): (bool, bool) = {
        let row = connection
            .query_one(
                "SELECT default_value IS NULL, description IS NULL
                 FROM session_variable_defaults WHERE id = $1",
                &[&null_id],
            )
            .await?;
        (row.get(0), row.get(1))
    };
    assert!(value_is_null && description_is_null);
    Ok(())
}

#[tokio::test]
async fn variable_list_annotates_drift_after_visibility_filtering() -> Result<()> {
    let fixture = Fixture::open().await?;
    let template = synthetic_template(TEMPLATE).context("synthetic template")?;
    let id = seed(
        &fixture,
        TEMPLATE,
        None,
        &template.default_value,
        "custom",
        false,
    )
    .await?;
    seed(
        &fixture,
        TEMPLATE,
        Some(FOREIGN),
        &json!("foreign"),
        "custom",
        false,
    )
    .await?;
    seed(&fixture, NAME, Some(CLAIM), &Value::Null, "custom", false).await?;
    seed(
        &fixture,
        "synthetic_deleted_annotation",
        Some(CLAIM),
        &Value::Null,
        "custom",
        true,
    )
    .await?;
    let connection = fixture.pool.get().await?;
    connection
        .execute(
            "UPDATE session_variable_defaults SET description = $2 WHERE id = $1",
            &[&id, &template.description],
        )
        .await?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let project = CLAIM.to_string();
    let list = || {
        list_variable_definitions(
            &fixture.pool,
            Some(&project),
            None,
            false,
            synthetic_template,
        )
    };
    let (status, body) = list().await;
    assert_eq!(status, 200, "list variable definitions: {body}");
    assert_eq!(body["status"], "success");
    assert_eq!(body["count"], 2);
    assert_eq!(body["variables"][0]["id"], id.to_string());
    assert_eq!(body["variables"][0]["has_template_update"], false);
    assert_eq!(body["variables"][1]["name"], NAME);
    assert_eq!(body["variables"][1]["has_template_update"], false);
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());

    connection
        .execute(
            "UPDATE session_variable_defaults SET description = NULL WHERE id = $1",
            &[&id],
        )
        .await?;
    let (status, body) = list().await;
    assert_eq!(status, 200);
    assert_eq!(body["variables"][0]["has_template_update"], true);
    Ok(())
}

#[tokio::test]
async fn variable_toggle_pins_enabled_and_publishes_one_revision() -> Result<()> {
    let fixture = Fixture::open().await?;
    let id = seed(&fixture, NAME, None, &json!(47), "installed", false)
        .await?
        .to_string();
    seed(&fixture, &id, None, &json!(22), "custom", false).await?;
    seed(&fixture, NAME, Some(CLAIM), &json!(12), "custom", false).await?;
    let tombstone = "synthetic_toggle_tombstone";
    seed(&fixture, tombstone, None, &Value::Null, "custom", true).await?;
    let mut expected = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    for (selector, enabled) in [(id.as_str(), false), (NAME, true)] {
        let (status, body) = toggle_variable(&fixture.pool, selector).await;
        assert_eq!(status, 200, "toggle by {selector}: {body}");
        assert_eq!(body["status"], "success");
        assert_eq!(body["variable"]["id"], id);
        assert_eq!(body["variable"]["enabled"], enabled);

        let actual = stored(&fixture).await?;
        let updated = actual["rows"]
            .as_array()
            .context("stored rows")?
            .iter()
            .find(|row| row["id"] == id)
            .context("toggled row")?;
        let row = expected["rows"]
            .as_array_mut()
            .context("original rows")?
            .iter_mut()
            .find(|row| row["id"] == id)
            .context("original row")?;
        assert_ne!(updated["updated_at"], row["updated_at"]);
        row["enabled"] = json!(enabled);
        row["enabled_pinned"] = json!(true);
        row["updated_at"] = updated["updated_at"].clone();
        let revision = expected["revision"].as_i64().unwrap_or_default() + 1;
        expected["revision"] = json!(revision);
        assert_eq!(actual, expected);
        assert_eq!(
            revisions.through_fence().await?,
            [format!("variables:{revision}")]
        );
    }

    for selector in [tombstone, "synthetic_missing_toggle"] {
        let (status, body) = toggle_variable(&fixture.pool, selector).await;
        assert_eq!(status, 404);
        assert_eq!(
            body,
            json!({"detail": format!("Session variable default {selector} not found")})
        );
    }
    assert_eq!(stored(&fixture).await?, expected);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn variable_delete_sets_tombstone_and_publishes_one_revision() -> Result<()> {
    let fixture = Fixture::open().await?;
    let id = seed(&fixture, NAME, None, &json!(29), "custom", false)
        .await?
        .to_string();
    let uuid_target = seed(
        &fixture,
        "synthetic_delete_by_uuid",
        None,
        &json!(31),
        "custom",
        false,
    )
    .await?
    .to_string();
    let shadow = seed(&fixture, &uuid_target, None, &json!(33), "custom", false)
        .await?
        .to_string();
    let mut expected = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;

    for (selector, target) in [
        (NAME, id.as_str()),
        (uuid_target.as_str(), uuid_target.as_str()),
    ] {
        let (status, body) = delete_variable(&fixture.pool, selector).await;
        assert_eq!(status, 200, "delete by {selector}: {body}");
        assert_eq!(body, json!({"status": "success", "deleted": true}));

        let actual = stored(&fixture).await?;
        let deleted = actual["rows"]
            .as_array()
            .context("stored rows")?
            .iter()
            .find(|row| row["id"] == target)
            .context("deleted row")?;
        let row = expected["rows"]
            .as_array_mut()
            .context("original rows")?
            .iter_mut()
            .find(|row| row["id"] == target)
            .context("original row")?;
        assert!(deleted["deleted_at"].is_string());
        assert_eq!(deleted["deleted_at"], deleted["updated_at"]);
        assert_ne!(deleted["updated_at"], row["updated_at"]);
        row["deleted_at"] = deleted["deleted_at"].clone();
        row["updated_at"] = deleted["updated_at"].clone();
        let revision = expected["revision"].as_i64().unwrap_or_default() + 1;
        expected["revision"] = json!(revision);
        assert_eq!(actual, expected);
        assert_eq!(
            revisions.through_fence().await?,
            [format!("variables:{revision}")]
        );
    }

    let (status, body) =
        list_variable_definitions(&fixture.pool, None, None, false, synthetic_template).await;
    assert_eq!(status, 200);
    assert_eq!(body["count"], 1);
    assert_eq!(body["variables"][0]["id"], shadow);
    let (status, body) =
        list_variable_definitions(&fixture.pool, None, None, true, synthetic_template).await;
    assert_eq!(status, 200);
    assert_eq!(body["count"], 3);
    let rows = body["variables"]
        .as_array()
        .context("listed variable rows")?;
    for expected_id in [&id, &uuid_target, &shadow] {
        assert!(rows.iter().any(|row| row["id"] == expected_id.as_str()));
    }

    for selector in [NAME, "synthetic_missing_delete"] {
        let (status, body) = delete_variable(&fixture.pool, selector).await;
        assert_eq!(status, 404);
        assert_eq!(
            body,
            json!({"detail": format!("Session variable default {selector} not found")})
        );
    }
    assert_eq!(stored(&fixture).await?, expected);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn http_variable_list_filters_definitions_and_validates_query() -> Result<()> {
    let fixture = Fixture::open().await?;
    let global = "synthetic_live_global";
    let claim = "synthetic_live_claim";
    let foreign = "synthetic_live_foreign";
    let deleted = "synthetic_live_deleted";
    seed(&fixture, global, None, &json!(1), "installed", false).await?;
    seed(
        &fixture,
        foreign,
        Some(FOREIGN),
        &json!(2),
        "project",
        false,
    )
    .await?;
    let claim_id = seed(&fixture, claim, Some(CLAIM), &json!(3), "project", false).await?;
    let deleted_id = seed(
        &fixture,
        deleted,
        Some(CLAIM),
        &Value::Null,
        "project",
        true,
    )
    .await?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "UPDATE session_variable_defaults SET enabled = false WHERE id IN ($1, $2)",
            &[&claim_id, &deleted_id],
        )
        .await?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;

    let all = fixture
        .send(Method::GET, VARIABLES, &Value::Null, None)
        .await?;
    assert_eq!(all.body["status"], "success", "HTTP list: {}", all.body);
    assert_status(&all, 200, "HTTP list variable definitions");
    assert_eq!(all.body["count"], 3);
    assert_eq!(all.body["variables"][0]["name"], claim);
    assert_eq!(all.body["variables"][1]["name"], foreign);
    assert_eq!(all.body["variables"][2]["name"], global);
    let row = &all.body["variables"][2];
    assert_eq!(row["source"], "installed");
    assert_eq!(row["value"], 1);
    assert_eq!(row["has_template_update"], false);

    let filtered = fixture
        .send(
            Method::GET,
            &format!("{VARIABLES}?project_id={CLAIM}&enabled=false&include_deleted=yes"),
            &Value::Null,
            None,
        )
        .await?;
    assert_status(&filtered, 200, "HTTP list with project and boolean filters");
    assert_eq!(filtered.body["count"], 2);
    assert_eq!(filtered.body["variables"][0]["id"], claim_id.to_string());
    assert_eq!(filtered.body["variables"][1]["id"], deleted_id.to_string());
    assert!(filtered.body["variables"][1]["deleted_at"].is_string());

    for field in ["enabled", "include_deleted"] {
        let invalid = fixture
            .send(
                Method::GET,
                &format!("{VARIABLES}?{field}=invalid"),
                &Value::Null,
                None,
            )
            .await?;
        assert_status(&invalid, 422, "invalid HTTP variable list boolean");
        assert_eq!(invalid.body["detail"][0]["loc"], json!(["query", field]));
        assert_eq!(invalid.body["detail"][0]["type"], "bool_parsing");
    }
    assert_eq!(fixture.relays(), 0);
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn http_variable_list_confines_browser_before_counting() -> Result<()> {
    let fixture = Fixture::open().await?;
    let global = "synthetic_live_global";
    let project = "synthetic_live_project";
    let foreign = "synthetic_live_foreign";
    seed(&fixture, global, None, &json!(1), "installed", false).await?;
    seed(&fixture, project, Some(CLAIM), &json!(2), "project", false).await?;
    seed(
        &fixture,
        foreign,
        Some(FOREIGN),
        &json!(3),
        "project",
        false,
    )
    .await?;
    let cookie = fixture.confined_cookie(&CLAIM.to_string());
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    for uri in [
        VARIABLES.to_owned(),
        format!("{VARIABLES}?project_id={CLAIM}"),
    ] {
        let reply = fixture
            .send(Method::GET, &uri, &Value::Null, Some(&cookie))
            .await?;
        assert_eq!(reply.body["count"], 2, "confined HTTP list: {}", reply.body);
        assert_status(&reply, 200, "HTTP variable list with confined cookie");
        let rows = reply.body["variables"]
            .as_array()
            .context("variable rows")?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], global);
        assert_eq!(rows[1]["name"], project);
    }

    let foreign = fixture
        .send(
            Method::GET,
            &format!("{VARIABLES}?project_id={FOREIGN}"),
            &Value::Null,
            Some(&cookie),
        )
        .await?;
    assert_status(&foreign, 403, "foreign variable list project selector");
    assert_eq!(foreign.body, json!({"error": "Browser project mismatch"}));
    assert_eq!(fixture.relays(), 0);
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn variable_definition_matrix_preserves_presence_and_provenance() -> Result<()> {
    let fixture = Fixture::open().await?;
    let before = stored(&fixture).await?["revision"].as_i64();
    let mut revisions = fixture.watch_revisions().await?;
    let payload = json!({"name": NAME, "value": {"flag": true}, "tags": ["user"]});
    let created = fixture
        .send(Method::POST, VARIABLES, &payload, None)
        .await?;
    assert_status(&created, 200, "HTTP create variable");
    let row = &created.body["variable"];
    let id = row["id"].as_str().context("created variable id")?;
    assert_eq!(row["name"], NAME);
    assert_eq!(row["variable"], NAME);
    assert_eq!(row["kind"], "variable");
    assert_eq!(row["source"], "custom");
    assert_eq!(row["tags"], json!(["user"]));
    assert_eq!(row["value"], payload["value"]);
    assert_eq!(
        serde_json::from_str::<Value>(row["definition_json"].as_str().context("body JSON")?)?["value"],
        payload["value"]
    );
    let state = stored(&fixture).await?;
    assert_eq!(state["rows"][0]["id"], id);
    assert_eq!(state["rows"][0]["default_value"], payload["value"]);
    let revision = state["revision"].as_i64().context("variables revision")?;
    assert_eq!(revision, before.unwrap_or_default() + 1);
    assert_eq!(
        revisions.through_fence().await?,
        [format!("variables:{revision}")]
    );

    let duplicate = fixture
        .send(Method::POST, VARIABLES, &payload, None)
        .await?;
    assert_status(&duplicate, 409, "HTTP create conflict");
    assert_eq!(stored(&fixture).await?, state);

    let toggled = fixture
        .send(
            Method::PUT,
            &format!("{VARIABLES}/{id}/toggle"),
            &Value::Null,
            None,
        )
        .await?;
    assert_status(&toggled, 200, "HTTP toggle variable");
    assert_eq!(toggled.body["variable"]["enabled"], false);
    assert_eq!(stored(&fixture).await?["rows"][0]["enabled_pinned"], true);
    let listed = fixture
        .send(
            Method::GET,
            &format!("{VARIABLES}?enabled=false"),
            &Value::Null,
            None,
        )
        .await?;
    assert_status(&listed, 200, "HTTP list disabled variables");
    assert_eq!(listed.body["count"], 1);
    assert_eq!(listed.body["variables"][0]["name"], NAME);

    let restore = fixture
        .send(
            Method::POST,
            &format!("{VARIABLES}/{NAME}/restore-from-template"),
            &Value::Null,
            None,
        )
        .await?;
    assert_status(&restore, 404, "HTTP restore without a matching template");
    assert_eq!(
        restore.body,
        json!({"detail": format!("No bundled template found for '{NAME}'")})
    );
    let deleted = fixture
        .send(
            Method::DELETE,
            &format!("{VARIABLES}/{id}"),
            &Value::Null,
            None,
        )
        .await?;
    assert_status(&deleted, 200, "HTTP delete variable");
    assert_eq!(deleted.body, json!({"status": "success", "deleted": true}));
    assert!(stored(&fixture).await?["rows"][0]["deleted_at"].is_string());
    let live = fixture
        .send(Method::GET, VARIABLES, &Value::Null, None)
        .await?;
    assert_status(&live, 200, "HTTP list excludes tombstones");
    assert_eq!(live.body["count"], 0);
    let all = fixture
        .send(
            Method::GET,
            &format!("{VARIABLES}?include_deleted=true"),
            &Value::Null,
            None,
        )
        .await?;
    assert_status(&all, 200, "HTTP list includes requested tombstones");
    assert_eq!(all.body["variables"][0]["id"], id);
    Ok(())
}

#[tokio::test]
async fn http_variable_put_distinguishes_absent_null_and_value() -> Result<()> {
    let fixture = Fixture::open().await?;
    let initial = json!({"flag": true});
    let id = seed(&fixture, NAME, None, &initial, "custom", false).await?;
    let before = stored(&fixture).await?;
    assert_eq!(before["rows"][0]["enabled_pinned"], false);
    let revision = before["revision"].as_i64().unwrap_or_default();
    let mut revisions = fixture.watch_revisions().await?;
    let by_id = format!("{VARIABLES}/{id}");
    let by_name = format!("{VARIABLES}/{NAME}");

    let omitted = fixture
        .send(
            Method::PUT,
            &by_id,
            &json!({"description": "Updated.", "enabled": false}),
            None,
        )
        .await?;
    assert_status(&omitted, 200, "HTTP update by id with omitted value");
    assert_eq!(omitted.body["variable"]["value"], initial);
    assert_eq!(omitted.body["variable"]["description"], "Updated.");
    assert_eq!(stored(&fixture).await?["rows"][0]["enabled_pinned"], true);

    let explicit_null = fixture
        .send(Method::PUT, &by_name, &json!({"value": null}), None)
        .await?;
    assert_status(
        &explicit_null,
        200,
        "HTTP update by name with explicit null",
    );
    assert_eq!(explicit_null.body["variable"]["value"], Value::Null);
    let after_null = stored(&fixture).await?;
    assert_eq!(after_null["rows"][0]["default_value"], Value::Null);
    assert_eq!(after_null["rows"][0]["enabled_pinned"], true);

    let supplied = fixture
        .send(Method::PUT, &by_id, &json!({"value": false}), None)
        .await?;
    assert_status(&supplied, 200, "HTTP update by id with an explicit value");
    assert_eq!(supplied.body["variable"]["value"], false);
    let after_writes = stored(&fixture).await?;
    assert_eq!(after_writes["rows"][0]["default_value"], false);
    assert_eq!(after_writes["revision"], revision + 3);

    let empty = fixture
        .send(Method::PUT, &by_name, &json!({}), None)
        .await?;
    assert_status(&empty, 400, "HTTP update with no fields");
    assert_eq!(empty.body, json!({"detail": "No fields to update"}));
    assert_eq!(stored(&fixture).await?, after_writes);
    assert_eq!(fixture.relays(), 0);
    assert_eq!(
        revisions.through_fence().await?,
        (1..=3)
            .map(|offset| format!("variables:{}", revision + offset))
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[tokio::test]
async fn mcp_variable_list_reads_seeded_definitions() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture, NAME, None, &Value::Null, "custom", false).await?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let answer = fixture
        .registry
        .call(SERVER, "list_variables", operator(), json!({}))
        .await;
    assert!(answer.is_ok(), "native variable list: {answer:?}");
    let answer = answer?;
    assert_eq!(answer["count"], 1);
    assert_eq!(answer["variables"][0]["name"], NAME);
    assert_eq!(stored(&fixture).await?, before);

    let project_name = format!("{NAME}_project");
    seed(
        &fixture,
        &project_name,
        Some(CLAIM),
        &json!("project"),
        "custom",
        false,
    )
    .await?;
    seed(
        &fixture,
        "synthetic_foreign_default",
        Some(FOREIGN),
        &json!("foreign"),
        "custom",
        false,
    )
    .await?;
    seed(
        &fixture,
        "synthetic_deleted_default",
        Some(CLAIM),
        &json!("deleted"),
        "custom",
        true,
    )
    .await?;
    let before = stored(&fixture).await?;
    let answer = fixture
        .registry
        .call(
            SERVER,
            "list_variables",
            operator(),
            json!({"project_id": CLAIM, "enabled": true}),
        )
        .await?;
    assert_eq!(answer["success"], true);
    assert_eq!(answer["count"], 2);
    assert_eq!(answer["variables"][0]["name"], NAME);
    assert_eq!(answer["variables"][1]["name"], project_name);
    assert_eq!(answer["variables"][1]["project_id"], CLAIM.to_string());
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn mcp_variable_detail_reads_seeded_definition() -> Result<()> {
    let fixture = Fixture::open().await?;
    let id = seed(&fixture, NAME, None, &Value::Null, "custom", false).await?;
    seed(&fixture, NAME, Some(CLAIM), &json!(true), "custom", false).await?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let answer = fixture
        .registry
        .call(
            SERVER,
            "get_variable_definition",
            operator(),
            json!({"name": NAME}),
        )
        .await;
    assert!(answer.is_ok(), "native variable detail: {answer:?}");
    let answer = answer?;
    assert_eq!(answer["success"], true);
    assert_eq!(answer["variable"]["id"], id.to_string());
    assert_eq!(answer["variable"]["value"], Value::Null);
    assert_eq!(answer["variable"]["source"], "custom");
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}

fn file_probe(fixture: &Fixture) -> Result<PathBuf> {
    let root = fixture.home().join("workflows").join("variables");
    fs::create_dir_all(&root)?;
    let path = root.join(format!("{NAME}.yaml"));
    fs::write(&path, b"existing fixture\n")?;
    Ok(path)
}

#[tokio::test]
async fn variable_file_effects_stay_under_verified_root() -> Result<()> {
    let fixture = Fixture::open().await?;
    seed(&fixture, NAME, None, &json!(true), "custom", false).await?;
    let path = file_probe(&fixture)?;
    let before = stored(&fixture).await?;
    let answer = fixture
        .registry
        .call(SERVER, "export_variable", operator(), json!({"name": NAME}))
        .await;
    let expected = format!(
        "name: {NAME}\ntype: variable\nvariable: {NAME}\nvalue: true\ndescription: Synthetic default.\n"
    );
    assert_eq!(
        answer
            .as_ref()
            .ok()
            .and_then(|value| value.get("yaml_content")),
        Some(&json!(expected)),
        "native read-only export: {answer:?}"
    );
    assert_eq!(stored(&fixture).await?, before);
    assert_eq!(fs::read(&path)?, b"existing fixture\n");
    assert_eq!(
        fs::read_dir(path.parent().context("fixture parent")?)?.count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn native_mcp_variable_mutations_publish_and_remove_global_export() -> Result<()> {
    let fixture = Fixture::open().await?;
    let yaml = fixture
        .home()
        .join("workflows/variables")
        .join(format!("{NAME}.yaml"));
    let revision = stored(&fixture).await?["revision"]
        .as_i64()
        .unwrap_or_default();
    let mut revisions = fixture.watch_revisions().await?;
    let call = |tool, args| fixture.registry.call(SERVER, tool, operator(), args);

    let created = call(
        "create_variable",
        json!({"name": NAME, "value": true, "make_template": true}),
    )
    .await;
    assert!(created.is_ok(), "native variable create: {created:?}");
    let created = created?;
    assert_eq!(created["success"], true);
    assert_eq!(created["variable"]["name"], NAME);
    let initial = fs::read_to_string(&yaml)?;
    assert!(initial.contains("type: variable"), "{initial}");
    assert!(initial.contains("value: true"), "{initial}");

    let updated = call(
        "update_variable",
        json!({"name": NAME, "value": null, "description": "updated variable export", "make_template": true}),
    )
    .await?;
    assert_eq!(updated["success"], true);
    assert_eq!(updated["variable"]["id"], created["variable"]["id"]);
    let exported = fs::read_to_string(&yaml)?;
    assert!(exported.contains("value: true"), "{exported}");
    assert!(exported.contains("updated variable export"), "{exported}");
    assert_eq!(stored(&fixture).await?["rows"][0]["default_value"], true);

    let deleted = call("delete_variable", json!({"name": NAME})).await?;
    assert_eq!(deleted["success"], true);
    assert_eq!(deleted["deleted"]["id"], created["variable"]["id"]);
    assert!(!yaml.try_exists()?);
    assert!(!stored(&fixture).await?["rows"][0]["deleted_at"].is_null());
    assert_eq!(
        revisions.through_fence().await?,
        (1..=3)
            .map(|offset| format!("variables:{}", revision + offset))
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn delayed_mcp_variable_export_preserves_newer_committed_yaml() -> Result<()> {
    let delayed = delayed_file_runtime()?;
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let fixture = Fixture::open().await?;
            let call = |tool, args| fixture.registry.call(SERVER, tool, operator(), args);
            let yaml = fixture
                .home()
                .join("workflows/variables")
                .join(format!("{NAME}.yaml"));
            let created = call(
                "create_variable",
                json!({"name": NAME, "value": 0, "make_template": true}),
            )
            .await?;
            assert_eq!(created["success"], true);
            let initial = fs::read_to_string(&yaml)
                .with_context(|| format!("read initial export at {}", yaml.display()))?;
            assert!(initial.contains("value: 0"), "{initial}");
            let mut revisions = fixture.watch_revisions().await?;

            let older = call(
                "update_variable",
                json!({"name": NAME, "value": 1, "make_template": true}),
            );
            let newer = async {
                let revision = revisions.next_revision().await?;
                assert!(revision.starts_with("variables:"), "{revision}");
                let newer = tokio::time::timeout(
                    Duration::from_secs(5),
                    call(
                        "update_variable",
                        json!({"name": NAME, "value": 2, "make_template": true}),
                    ),
                )
                .await
                .context("newer update and export did not finish")??;
                assert_eq!(newer["success"], true);
                let exported = fs::read_to_string(&yaml)
                    .with_context(|| format!("read newer export at {}", yaml.display()))?;
                assert!(exported.contains("value: 2"), "newer export: {exported}");
                Ok(())
            };
            let older = delay_first_file_effect(&delayed, older, newer).await??;
            assert_eq!(older["success"], true);
            assert_eq!(stored(&fixture).await?["rows"][0]["default_value"], 2);
            let exported = fs::read_to_string(&yaml)
                .with_context(|| format!("read final export at {}", yaml.display()))?;
            assert!(
                exported.contains("value: 2"),
                "stale variable export: {exported}"
            );
            Ok(())
        })
}

#[tokio::test]
async fn variable_s16_mcp_mutations_relay_without_local_effects() -> Result<()> {
    let fixture = Fixture::open().await?;
    let path = file_probe(&fixture)?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    for (uri, args) in [
        (
            format!("{TOOLS}/create_variable"),
            json!({"name": NAME, "value": true}),
        ),
        (
            format!("{TOOLS}/update_variable"),
            json!({"name": NAME, "value": null}),
        ),
        (format!("{TOOLS}/delete_variable"), json!({"name": NAME})),
    ] {
        let reply = fixture.send(Method::POST, &uri, &args, None).await?;
        assert_eq!(reply.body, json!({"backend": "proxy"}), "{uri}");
    }
    assert_eq!(fixture.relays(), 3);
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    assert_eq!(fs::read(&path)?, b"existing fixture\n");
    Ok(())
}

fn assert_reserved(reply: &Reply, name: &str) {
    assert_status(reply, 400, &format!("reserved variable {name}"));
    assert_eq!(
        reply.body,
        json!({"detail": format!(
            "Variable '{name}' is a reserved runtime name and cannot be authored as a definition. Choose a different name."
        )})
    );
}

#[tokio::test]
async fn http_variable_create_refuses_reserved_default() -> Result<()> {
    let fixture = Fixture::open().await?;
    let path = file_probe(&fixture)?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    for name in RESERVED {
        let reply = fixture
            .send(
                Method::POST,
                VARIABLES,
                &json!({"name": name, "value": 7}),
                None,
            )
            .await?;
        assert_reserved(&reply, name);
        assert_eq!(stored(&fixture).await?, before);
    }
    assert!(revisions.through_fence().await?.is_empty());
    assert_eq!(fs::read(&path)?, b"existing fixture\n");
    let control = fixture
        .send(
            Method::POST,
            VARIABLES,
            &json!({"name": NAME, "value": 7}),
            None,
        )
        .await?;
    assert_status(&control, 200, "unreserved HTTP create control");
    assert_eq!(control.body["variable"]["value"], 7);
    Ok(())
}

#[tokio::test]
async fn http_variable_update_refuses_reserved_default() -> Result<()> {
    let fixture = Fixture::open().await?;
    let path = file_probe(&fixture)?;
    let mut selectors = Vec::new();
    for name in RESERVED {
        let id = seed(&fixture, name, None, &json!(1), "custom", false).await?;
        selectors.push((name.to_owned(), name));
        selectors.push((id.to_string(), name));
    }
    seed(&fixture, NAME, None, &json!(3), "custom", false).await?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    for (selector, name) in selectors {
        let reply = update_in_isolation(&fixture, &selector, &json!({"value": null})).await?;
        assert_reserved(&reply, name);
        assert_eq!(stored(&fixture).await?, before);
    }
    assert!(revisions.through_fence().await?.is_empty());
    assert_eq!(fs::read(&path)?, b"existing fixture\n");
    let control = update_in_isolation(&fixture, NAME, &json!({"value": 7})).await?;
    assert_status(&control, 200, "unreserved HTTP update control");
    assert_eq!(control.body["variable"]["value"], 7);
    Ok(())
}

#[tokio::test]
async fn variable_insert_failure_keeps_tombstone() -> Result<()> {
    let fixture = Fixture::open().await?;
    let id = seed(&fixture, NAME, None, &json!(5), "custom", true).await?;
    fixture
        .install_failure_fixture(
            "CREATE FUNCTION reject_rule2_variable_insert() RETURNS trigger LANGUAGE plpgsql AS $$ \
           BEGIN IF NEW.name = 'synthetic_rule2_variable' AND NEW.default_value = '7'::jsonb THEN \
             RAISE EXCEPTION 'fixture variable insert failure'; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER reject_rule2_variable_insert BEFORE INSERT ON session_variable_defaults \
           FOR EACH ROW EXECUTE FUNCTION reject_rule2_variable_insert();",
        )
        .await?;
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    let rejected = create_in_isolation(&fixture, NAME, &json!(7)).await?;
    assert_status(
        &rejected,
        500,
        "isolated variable insert failure after cleanup",
    );
    assert!(
        !rejected
            .body
            .to_string()
            .contains("fixture variable insert failure")
    );
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    let control = create_in_isolation(&fixture, NAME, &json!(8)).await?;
    assert_status(&control, 200, "isolated variable replacement control");
    let after = stored(&fixture).await?;
    assert_eq!(
        after["rows"].as_array().context("stored defaults")?.len(),
        1
    );
    assert_ne!(after["rows"][0]["id"], id.to_string());
    assert_eq!(after["rows"][0]["default_value"], 8);
    assert_eq!(after["rows"][0]["deleted_at"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn variable_browser_list_filters_and_writes_refuse_at_door() -> Result<()> {
    let fixture = Fixture::open().await?;
    for (name, project, source) in [
        ("synthetic_rule2_global", None, "installed"),
        ("synthetic_rule2_project", Some(CLAIM), "project"),
        ("synthetic_rule2_foreign", Some(FOREIGN), "project"),
    ] {
        seed(
            &fixture,
            name,
            project,
            &json!("{\"legacy\": 1}"),
            source,
            false,
        )
        .await?;
    }
    let cookie = fixture.confined_cookie(&CLAIM.to_string());
    let before = stored(&fixture).await?;
    let mut revisions = fixture.watch_revisions().await?;
    for uri in [
        VARIABLES.to_owned(),
        format!("{VARIABLES}?project_id={CLAIM}"),
    ] {
        let reply = fixture
            .send(Method::GET, &uri, &Value::Null, Some(&cookie))
            .await?;
        assert_status(&reply, 200, &uri);
        let variables = reply.body["variables"]
            .as_array()
            .context("variables array")?;
        assert_eq!(reply.body["count"], variables.len());
        let names: Vec<_> = variables
            .iter()
            .filter_map(|row| row["name"].as_str())
            .collect();
        assert_eq!(names, ["synthetic_rule2_global", "synthetic_rule2_project"]);
        assert_eq!(variables[0]["source"], "installed");
        assert_eq!(variables[1]["source"], "project");
        assert!(
            variables
                .iter()
                .all(|row| row["value"] == json!({"legacy": 1}))
        );
    }
    let foreign = fixture
        .send(
            Method::GET,
            &format!("{VARIABLES}?project_id={FOREIGN}"),
            &Value::Null,
            Some(&cookie),
        )
        .await?;
    assert_status(&foreign, 403, "foreign project selector");
    assert_eq!(foreign.body, json!({"error": "Browser project mismatch"}));

    for (method, uri) in [
        (Method::POST, VARIABLES.to_owned()),
        (Method::PUT, format!("{VARIABLES}/{NAME}")),
        (Method::PUT, format!("{VARIABLES}/{NAME}/toggle")),
        (Method::DELETE, format!("{VARIABLES}/{NAME}")),
        (
            Method::POST,
            format!("{VARIABLES}/{NAME}/restore-from-template"),
        ),
    ] {
        let reply = fixture
            .send(method, &uri, &json!({}), Some(&cookie))
            .await?;
        assert_status(&reply, 403, &uri);
        assert!(reply.body.to_string().contains("browser_authority_refused"));
    }
    for tool in [
        "list_variables",
        "get_variable_definition",
        "create_variable",
        "update_variable",
        "delete_variable",
        "export_variable",
    ] {
        let reply = fixture
            .send(
                Method::POST,
                &format!("{TOOLS}/{tool}"),
                &json!({}),
                Some(&cookie),
            )
            .await?;
        assert_status(&reply, 403, tool);
        assert!(reply.body.to_string().contains("browser_authority_refused"));
    }
    assert_eq!(fixture.relays(), 0);
    assert_eq!(stored(&fixture).await?, before);
    assert!(revisions.through_fence().await?.is_empty());
    Ok(())
}
