//! The native `gobby-communications` identity tools answer as Python's do
//! (`src/gobby/mcp_proxy/tools/communications.py`, `link_identity`, `list_identities` and
//! `unlink_identity`) over identities planted in an isolated run database: the threaded
//! capture's identity, linked to the planted session, and the recorded
//! `comms_ext_mcp_link_identity_ok` seed's identity, linked to none.
//!
//! A success is the payload without `success`, which Python's
//! `normalize_internal_success_result` (`mcp_proxy/tools/internal.py`) strips; a refusal is
//! Python's own dict, which the gateway marks `success: false`.

#[path = "common/captures.rs"]
mod captures;
#[path = "common/hub.rs"]
mod hub;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_comms::mcp::CommsTools;
use gobby_core::mcp::{ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use hub::{Fixture, PROJECT, SESSION_SEQ};
use serde_json::{Value, json};

const SERVER: &str = "gobby-communications";
const LINKED_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_mcp_link_identity.json");
const LINKED_OK_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_ext_mcp_link_identity_ok.json");
const UNLINK_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_mcp_unlink_identity.json");
const LIST_RECORDED: &str =
    include_str!("../../../tests/contracts/v3/comms_mcp_list_identities.json");
/// The recorded seed: a Slack identity on the startup Slack channel, linked to no session.
const UNLINKED_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/comms_ext_mcp_link_identity_ok.sql");
const UNLINKED_ID: &str = "c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0101";

struct Tools {
    registry: ToolRegistry,
    db: Fixture,
    /// The threaded capture's identity as Python lists it.
    linked: Value,
    /// The seed's identity as Python lists it.
    unlinked: Value,
}

impl Tools {
    async fn open() -> Result<Option<Self>> {
        let Some(db) = Fixture::open().await? else {
            return Ok(None);
        };
        let threaded = db
            .plant_captures()
            .await?
            .into_iter()
            .find(|row| row["identity_id"].is_string())
            .context("the threaded capture names an identity")?;
        db.client.batch_execute(UNLINKED_SEED).await?;
        let user = &threaded["metadata_json"]["external_user_id"];
        let linked = json!({
            "id": threaded["identity_id"],
            "channel_id": threaded["channel_id"],
            "external_user_id": user,
            "external_username": user,
            "session_id": threaded["session_id"],
        });
        let unlinked = json!({
            "id": UNLINKED_ID,
            "channel_id": "5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0001",
            "external_user_id": "U0CORPUS0101",
            "external_username": "corpus-user",
            "session_id": null,
        });
        let registry = ToolRegistry::new(vec![Box::new(CommsTools::new(Arc::clone(&db.pool)))])?;
        Ok(Some(Self {
            registry,
            db,
            linked,
            unlinked,
        }))
    }

    async fn call(&self, tool: &str, project: Option<&str>, arguments: Value) -> Result<Value> {
        let context = ToolContext {
            project_id: project.map(str::to_owned),
            ..ToolContext::default()
        };
        self.registry
            .call(SERVER, tool, context, arguments)
            .await
            .map_err(|error| anyhow::anyhow!("{tool} failed: {error:?}"))
    }

    /// The session the identity `id` is linked to now.
    async fn linked_session(&self, id: &str) -> Result<Option<String>> {
        let row = self
            .db
            .client
            .query_one(
                "SELECT session_id::text FROM comms_identities WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?;
        Ok(row.try_get(0)?)
    }
}

/// `list_identities` names no order (`storage/communications.py`, `list_identities` has no
/// `ORDER BY`), so a listing compares as a set of rows.
fn identity_set(answer: &Value) -> Result<BTreeSet<String>> {
    answer["identities"]
        .as_array()
        .context("an identities list")?
        .iter()
        .map(|row| serde_json::to_string(row).map_err(Into::into))
        .collect()
}

fn rows(rows: &[&Value]) -> Result<BTreeSet<String>> {
    identity_set(&json!({"identities": rows}))
}

fn recorded_result(recorded: &str) -> Result<Value> {
    let case: Value = serde_json::from_str(recorded)?;
    Ok(case["response"]["result"].clone())
}

fn recorded_arguments(recorded: &str) -> Result<Value> {
    let case: Value = serde_json::from_str(recorded)?;
    Ok(case["invocation"]["arguments"].clone())
}

fn value_error(error: &str) -> Value {
    json!({"success": false, "error": error, "error_type": "ValueError"})
}

/// The three tools carry Python's descriptions, parameters and read-only flags. The pool is
/// never reached, so the check runs with no test hub.
#[test]
fn descriptors_match_python() -> Result<()> {
    let pool = Pool::build(
        "postgresql://comms-test@127.0.0.1:1/comms_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-comms-descriptor".into(),
            acquire_timeout: Duration::from_millis(100),
        },
    )?;
    let registry = ToolRegistry::new(vec![Box::new(CommsTools::new(Arc::new(pool)))])?;
    let expected = [
        (
            "link_identity",
            "Manually link an external user to a Gobby session.",
            false,
            &["channel", "external_user_id", "session_id"][..],
            &["channel", "external_user_id", "session_id"][..],
        ),
        (
            "list_identities",
            "List identity mappings with optional filters.",
            true,
            &["session_id", "channel"][..],
            &[][..],
        ),
        (
            "unlink_identity",
            "Remove session link from an identity.",
            false,
            &["identity_id"][..],
            &["identity_id"][..],
        ),
    ];
    for (name, description, read_only, properties, required) in expected {
        let tool = registry
            .tool(SERVER, name)
            .with_context(|| format!("the native {name}"))?;
        assert_eq!(tool.description(), description, "{name}");
        assert_eq!(tool.read_only(), read_only, "{name}");
        let schema = tool.input_schema();
        assert_eq!(
            schema["properties"]
                .as_object()
                .map(|fields| fields.keys().cloned().collect::<BTreeSet<_>>()),
            Some(properties.iter().map(|&key| key.to_owned()).collect()),
            "{name}"
        );
        let mut listed: Vec<String> = schema["required"]
            .as_array()
            .map(|keys| {
                keys.iter()
                    .filter_map(|key| key.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        listed.sort();
        let mut wanted: Vec<String> = required.iter().map(|&key| key.to_owned()).collect();
        wanted.sort();
        assert_eq!(listed, wanted, "{name}");
    }
    Ok(())
}

/// Unfiltered, by channel, by session reference, and the recorded empty listing's shape.
#[tokio::test]
async fn list_identities_filters_as_python() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    let both = rows(&[&tools.linked, &tools.unlinked])?;
    let recorded = recorded_result(LIST_RECORDED)?;
    let unfiltered = tools
        .call("list_identities", None, recorded_arguments(LIST_RECORDED)?)
        .await?;
    assert_eq!(
        unfiltered
            .as_object()
            .map(|keys| keys.keys().collect::<Vec<_>>()),
        recorded
            .as_object()
            .map(|keys| keys.keys().collect::<Vec<_>>())
    );
    assert_eq!(identity_set(&unfiltered)?, both);

    let slack = tools
        .call("list_identities", None, json!({"channel": "corpus-slack"}))
        .await?;
    assert_eq!(identity_set(&slack)?, both);
    let telegram = tools
        .call(
            "list_identities",
            None,
            json!({"channel": "corpus-telegram"}),
        )
        .await?;
    assert_eq!(telegram, json!({"identities": []}));
    // Python's `if channel:` reads an empty name as no filter.
    let unnamed = tools
        .call("list_identities", None, json!({"channel": ""}))
        .await?;
    assert_eq!(identity_set(&unnamed)?, both);

    let by_seq = tools
        .call(
            "list_identities",
            Some(PROJECT),
            json!({"session_id": format!("#{SESSION_SEQ}")}),
        )
        .await?;
    assert_eq!(identity_set(&by_seq)?, rows(&[&tools.linked])?);
    let by_uuid = tools
        .call(
            "list_identities",
            None,
            json!({"session_id": tools.linked["session_id"], "channel": "corpus-slack"}),
        )
        .await?;
    assert_eq!(identity_set(&by_uuid)?, rows(&[&tools.linked])?);
    Ok(())
}

/// Python resolves the session before the channel, so a bad reference wins over a missing
/// channel; a missing channel alone answers without `error_type`.
#[tokio::test]
async fn list_identities_refusals_match_python() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    assert_eq!(
        tools
            .call(
                "list_identities",
                None,
                json!({"channel": "corpus-missing"})
            )
            .await?,
        json!({"success": false, "error": "Channel 'corpus-missing' not found"})
    );
    assert_eq!(
        tools
            .call(
                "list_identities",
                None,
                json!({"session_id": "corpus-no-session", "channel": "corpus-missing"}),
            )
            .await?,
        value_error("Session 'corpus-no-session' not found")
    );
    assert_eq!(
        tools
            .call("list_identities", None, json!({"session_id": ""}))
            .await?,
        value_error("Empty session reference")
    );
    Ok(())
}

/// The recorded success links the seed's identity and answers its id; the row now names
/// the session. The recorded `@session_id:seat@` stands for the planted session.
#[tokio::test]
async fn link_identity_links_the_recorded_identity() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    let session = tools.linked["session_id"]
        .as_str()
        .context("the planted session")?
        .to_owned();
    let mut arguments = recorded_arguments(LINKED_OK_RECORDED)?;
    arguments["session_id"] = json!(session);
    let answer = tools.call("link_identity", None, arguments).await?;
    assert_eq!(answer, recorded_result(LINKED_OK_RECORDED)?);
    assert_eq!(tools.linked_session(UNLINKED_ID).await?, Some(session));

    // A `#N` reference resolves in the call's project, as Python's does.
    tools
        .call("unlink_identity", None, json!({"identity_id": UNLINKED_ID}))
        .await?;
    let answer = tools
        .call(
            "link_identity",
            Some(PROJECT),
            json!({
                "channel": "corpus-slack",
                "external_user_id": "U0CORPUS0101",
                "session_id": format!("#{SESSION_SEQ}"),
            }),
        )
        .await?;
    assert_eq!(answer, json!({"identity_id": UNLINKED_ID}));
    assert_eq!(
        tools.linked_session(UNLINKED_ID).await?.as_deref(),
        tools.linked["session_id"].as_str()
    );
    Ok(())
}

/// Python looks up the channel, then the identity, then resolves the session: each refusal
/// answers before the next lookup, and only the session's carries `error_type`.
#[tokio::test]
async fn link_identity_refusals_match_python() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    let recorded: Value = serde_json::from_str(LINKED_RECORDED)?;
    assert_eq!(
        tools
            .call("link_identity", None, recorded_arguments(LINKED_RECORDED)?)
            .await?,
        recorded["response"]
    );
    assert_eq!(
        tools
            .call(
                "link_identity",
                None,
                json!({
                    "channel": "corpus-missing",
                    "external_user_id": "U0CORPUS0101",
                    "session_id": "corpus-no-session",
                }),
            )
            .await?,
        json!({"success": false, "error": "Channel 'corpus-missing' not found"})
    );
    assert_eq!(
        tools
            .call(
                "link_identity",
                None,
                json!({
                    "channel": "corpus-slack",
                    "external_user_id": "U0CORPUS0101",
                    "session_id": "corpus-no-session",
                }),
            )
            .await?,
        value_error("Session 'corpus-no-session' not found")
    );
    assert_eq!(
        tools
            .call(
                "link_identity",
                None,
                json!({
                    "channel": "corpus-slack",
                    "external_user_id": "U0CORPUS0101",
                    "session_id": format!("#{SESSION_SEQ}"),
                }),
            )
            .await?,
        value_error(&format!(
            "Cannot resolve session #{SESSION_SEQ}: project context is required for #N \
             lookups. Pass a full UUID or ensure project context is set."
        ))
    );
    assert_eq!(tools.linked_session(UNLINKED_ID).await?, None);
    Ok(())
}

/// An identity id the server cannot cast answers the server's own message.
#[tokio::test]
async fn unlink_identity_answers_the_servers_message() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    let answer = tools
        .call("unlink_identity", None, json!({"identity_id": "no-uuid"}))
        .await?;
    assert_eq!(
        answer,
        json!({
            "success": false,
            "error": "invalid input syntax for type uuid: \"no-uuid\"",
        })
    );
    Ok(())
}

/// Unlinking clears the session; an id no row has answers the recorded empty success.
#[tokio::test]
async fn unlink_identity_clears_the_session() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    let linked = tools.linked["id"].as_str().context("the linked identity")?;
    let answer = tools
        .call("unlink_identity", None, json!({"identity_id": linked}))
        .await?;
    assert_eq!(answer, recorded_result(UNLINK_RECORDED)?);
    assert_eq!(tools.linked_session(linked).await?, None);
    assert_eq!(
        tools
            .call(
                "unlink_identity",
                None,
                recorded_arguments(UNLINK_RECORDED)?
            )
            .await?,
        recorded_result(UNLINK_RECORDED)?
    );
    Ok(())
}
