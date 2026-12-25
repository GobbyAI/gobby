//! The native `gobby-communications:get_messages` answers as Python's tool does
//! (`src/gobby/mcp_proxy/tools/communications.py`, `get_messages`) over the recorded message
//! captures planted in an isolated run database.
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
const TOOL: &str = "get_messages";
const RECORDED: &str = include_str!("../../../tests/contracts/v3/comms_mcp_get_messages.json");

/// Each capture's `created_at` as Python's `datetime.isoformat()` spells it, oldest first:
/// with microseconds, then without a fraction when the microsecond is 0.
const CREATED_AT: [&str; 3] = [
    "2026-01-02T03:04:05.123456+00:00",
    "2026-01-02T03:04:06+00:00",
    "2026-01-02T03:04:07+00:00",
];

struct Tools {
    registry: ToolRegistry,
    /// Keeps the run database alive while the registry reads it.
    _db: Fixture,
    /// The planted messages as Python answers them, oldest first.
    rows: Vec<Value>,
}

impl Tools {
    async fn open() -> Result<Option<Self>> {
        let Some(db) = Fixture::open().await? else {
            return Ok(None);
        };
        let rows = db
            .plant_captures()
            .await?
            .iter()
            .zip(CREATED_AT)
            .map(|(row, created_at)| {
                json!({
                    "id": row["id"],
                    "channel_id": row["channel_id"],
                    "direction": row["direction"],
                    "content": row["content"],
                    "created_at": created_at,
                    "session_id": row["session_id"],
                })
            })
            .collect();
        let registry = ToolRegistry::new(vec![Box::new(CommsTools::new(Arc::clone(&db.pool)))])?;
        Ok(Some(Self {
            registry,
            _db: db,
            rows,
        }))
    }

    async fn call(&self, project: Option<&str>, arguments: Value) -> Result<Value> {
        let context = ToolContext {
            project_id: project.map(str::to_owned),
            ..ToolContext::default()
        };
        self.registry
            .call(SERVER, TOOL, context, arguments)
            .await
            .map_err(|error| anyhow::anyhow!("{TOOL} failed: {error:?}"))
    }

    /// The planted rows at `indexes` (oldest is 0), newest first.
    fn newest_first(&self, indexes: &[usize]) -> Value {
        json!({"messages": indexes.iter().rev().map(|&index| self.rows[index].clone()).collect::<Vec<_>>()})
    }
}

/// The tool is registered read-only with Python's description and parameters. The pool is
/// never reached, so the check runs with no test hub.
#[test]
fn descriptor_matches_python() -> Result<()> {
    let pool = Pool::build(
        "postgresql://comms-test@127.0.0.1:1/comms_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-comms-descriptor".into(),
            acquire_timeout: Duration::from_millis(100),
        },
    )?;
    let registry = ToolRegistry::new(vec![Box::new(CommsTools::new(Arc::new(pool)))])?;
    let tool = registry
        .tool(SERVER, TOOL)
        .context("the native get_messages")?;
    assert!(tool.read_only());
    assert_eq!(tool.description(), "Get message history for a channel.");
    let properties = &tool.input_schema()["properties"];
    assert_eq!(
        properties
            .as_object()
            .map(|fields| fields.keys().cloned().collect::<BTreeSet<_>>()),
        Some(BTreeSet::from(
            ["channel", "session_id", "direction", "limit"].map(str::to_owned)
        ))
    );
    assert_eq!(properties["limit"]["default"], json!(50));
    Ok(())
}

/// With no filter every message answers, newest first, each with the recorded case's six
/// keys and Python's `isoformat()` spelling of `created_at`.
#[tokio::test]
async fn unfiltered_list_has_the_recorded_shape() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    let answer = tools.call(None, json!({})).await?;
    assert_eq!(answer, tools.newest_first(&[0, 1, 2]));

    let recorded: Value = serde_json::from_str(RECORDED)?;
    let keys = |message: &Value| {
        message
            .as_object()
            .map(|fields| fields.keys().cloned().collect::<BTreeSet<_>>())
    };
    let recorded_keys = keys(&recorded["response"]["result"]["messages"][0]);
    assert!(recorded_keys.is_some());
    for message in answer["messages"].as_array().context("messages")? {
        assert_eq!(keys(message), recorded_keys);
    }
    // An empty channel name filters nothing, as Python's `if channel:` reads it.
    assert_eq!(
        tools.call(None, json!({"channel": ""})).await?,
        tools.newest_first(&[0, 1, 2])
    );
    Ok(())
}

/// Channel by name, direction and limit each narrow the list as Python's do.
#[tokio::test]
async fn operator_question_is_internal_to_the_message_store() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    let message_id = tools.rows[0]["id"].as_str().context("planted message id")?;
    tools
        ._db
        .client
        .execute(
            "UPDATE comms_messages
         SET metadata_json = jsonb_set(metadata_json, '{operator_question}', $1)
         WHERE id::text = $2",
            &[&json!({"kind": "terminal"}), &message_id],
        )
        .await?;
    assert_eq!(
        tools.call(None, json!({})).await?,
        tools.newest_first(&[0, 1, 2])
    );
    Ok(())
}

#[tokio::test]
async fn filters_and_limit() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    assert_eq!(
        tools
            .call(None, json!({"channel": "corpus-telegram"}))
            .await?,
        tools.newest_first(&[2])
    );
    assert_eq!(
        tools.call(None, json!({"channel": "corpus-slack"})).await?,
        tools.newest_first(&[0, 1])
    );
    assert_eq!(
        tools.call(None, json!({"direction": "inbound"})).await?,
        tools.newest_first(&[1])
    );
    assert_eq!(
        tools
            .call(
                None,
                json!({"channel": "corpus-slack", "direction": "outbound"})
            )
            .await?,
        tools.newest_first(&[0])
    );
    assert_eq!(
        tools.call(None, json!({"limit": 1})).await?,
        tools.newest_first(&[2])
    );
    assert_eq!(
        tools.call(None, json!({"limit": 0})).await?,
        json!({"messages": []})
    );
    Ok(())
}

/// A session reference resolves through Python's resolver: `#N` in the caller's project and
/// the session's UUID both name the threaded capture's session.
#[tokio::test]
async fn session_reference_resolves() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    let session = tools.rows[1]["session_id"]
        .as_str()
        .context("the threaded capture's session")?
        .to_owned();
    for reference in [format!("#{SESSION_SEQ}"), session] {
        assert_eq!(
            tools
                .call(Some(PROJECT), json!({"session_id": reference}))
                .await?,
            tools.newest_first(&[1]),
            "{reference}"
        );
    }
    Ok(())
}

/// An unknown channel and an unresolvable session answer Python's refusals. The session
/// resolves first, so with both bad the session refusal answers.
#[tokio::test]
async fn refusals_match_python() -> Result<()> {
    let Some(tools) = Tools::open().await? else {
        return Ok(());
    };
    assert_eq!(
        tools
            .call(None, json!({"channel": "corpus-missing"}))
            .await?,
        json!({"success": false, "error": "Channel 'corpus-missing' not found"})
    );
    let value_error =
        |error: &str| json!({"success": false, "error": error, "error_type": "ValueError"});
    assert_eq!(
        tools
            .call(
                Some(PROJECT),
                json!({"session_id": "corpus-no-session", "channel": "corpus-missing"})
            )
            .await?,
        value_error("Session 'corpus-no-session' not found")
    );
    assert_eq!(
        tools.call(Some(PROJECT), json!({"session_id": ""})).await?,
        value_error("Empty session reference")
    );
    assert_eq!(
        tools.call(None, json!({"session_id": "#7"})).await?,
        value_error(
            "Cannot resolve session #7: project context is required for #N lookups. Pass a \
             full UUID or ensure project context is set."
        )
    );
    Ok(())
}
