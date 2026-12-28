//! Hub rows for the dormant binding: what the lane's `Interactions` stores, publishes and
//! answers, and what `bind` builds, expires and inserts.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gobby_core::family::websocket::WsConnectionId;
use gobby_core::family::{Extensions, PublishRefused};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::binding::{NativeInteractions, StartupExpiryFailed, bind};
use super::db_tests::{Fixture, SESSION};
use super::tests::{Bindings, Connections, EQUAL, RecordingTurns, TurnCall, UNSET, arguments};
use super::{
    ConnectionFrames, ConversationLookup, PendingContext, PendingInteractionStore,
    PendingToolFrames, pending_tool_frame,
};
use crate::front_door::hook_execution::lanes::{HoldAdmission, Interactions};
use crate::front_door::hook_runtime::hold_open::{Hook, Interaction};

fn lookup() -> Arc<dyn ConversationLookup> {
    Bindings::new()
}

fn interactions(db: &Fixture, connections: &Arc<Connections>) -> Arc<NativeInteractions> {
    frames_into(db, connections.clone())
}

fn frames_into(db: &Fixture, connections: Arc<dyn ConnectionFrames>) -> Arc<NativeInteractions> {
    Arc::new(NativeInteractions::new(
        Arc::clone(&db.store),
        PendingToolFrames::new(connections, Some(lookup())),
    ))
}

/// The broker double that also signals each publish, so a row awaits the frame instead of
/// polling for it. `notify_one` keeps the permit when no one waits yet.
struct Signalling {
    inner: Arc<Connections>,
    published: Notify,
}

impl ConnectionFrames for Signalling {
    fn publish_where(
        &self,
        frame: String,
        selects: &dyn Fn(WsConnectionId) -> bool,
    ) -> Result<(), PublishRefused> {
        let published = self.inner.publish_where(frame, selects);
        self.published.notify_one();
        published
    }
}

/// A delivery holding the `Bash` tool, as the lane awaits it.
fn hold_tool(interactions: &Arc<NativeInteractions>) -> tokio::task::JoinHandle<Result<Value>> {
    let interactions = Arc::clone(interactions);
    tokio::spawn(async move {
        let arguments = arguments();
        let tool = Interaction::Tool {
            name: "Bash",
            arguments: &arguments,
        };
        interactions
            .resolve_with(SESSION, "claude", tool, None)
            .await
    })
}

/// The session's pending row, once the held delivery has stored it.
pub(super) async fn pending_id(db: &Fixture) -> Result<Uuid> {
    for _ in 0..200 {
        let row = db
            .admin
            .query_opt(
                "SELECT id FROM pending_interactions WHERE session_id = $1 AND status = 'pending'",
                &[&SESSION],
            )
            .await?;
        if let Some(row) = row {
            return Ok(row.try_get(0)?);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    anyhow::bail!("the held interaction stored no pending row")
}

/// `(kind, provider, tool_name, payload_json, timeout_seconds)` of one row.
pub(super) async fn stored(
    db: &Fixture,
    id: Uuid,
) -> Result<(String, String, Option<String>, Value, i32)> {
    let row = db
        .admin
        .query_one(
            "SELECT kind, provider, tool_name, payload_json, timeout_seconds \
             FROM pending_interactions WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok((
        row.try_get(0)?,
        row.try_get(1)?,
        row.try_get(2)?,
        row.try_get(3)?,
        row.try_get(4)?,
    ))
}

/// Row 1, Python hook_hold_open.py:176-184: a held tool is stored, its frame is published while
/// it waits, and the store's answer comes back unchanged.
#[tokio::test]
async fn serial_db_held_tool_is_stored_published_and_answered() -> Result<()> {
    let db = Fixture::new().await?;
    let connections = Connections::new(false);
    let signalling = Arc::new(Signalling {
        inner: Arc::clone(&connections),
        published: Notify::new(),
    });
    let held = hold_tool(&frames_into(&db, signalling.clone()));
    let id = pending_id(&db).await?;
    assert_eq!(
        stored(&db, id).await?,
        (
            "tool".into(),
            "claude".into(),
            Some("Bash".into()),
            json!({"tool_name": "Bash", "arguments": arguments()}),
            300
        )
    );
    tokio::time::timeout(Duration::from_secs(2), signalling.published.notified())
        .await
        .context("the held tool publishes its frame while it waits")?;
    let frame = pending_tool_frame(SESSION, id, "Bash", &arguments());
    assert_eq!(
        connections.published(),
        vec![(frame.to_string(), vec![UNSET, EQUAL])]
    );
    assert!(!held.is_finished(), "the hold waits for its answer");
    assert!(db.store.resolve(id, "approve_always", None).await?);
    assert_eq!(
        held.await??,
        json!({"decision": "approve_always", "response": null})
    );
    Ok(())
}

/// Row 3, Python :198-207: a held question is stored as `ask_user` with no tool name, publishes
/// nothing, and answers with its response.
#[tokio::test]
async fn serial_db_held_question_is_stored_and_answered_unpublished() -> Result<()> {
    let db = Fixture::new().await?;
    let connections = Connections::new(false);
    let interactions = interactions(&db, &connections);
    let held = tokio::spawn(async move {
        let question = json!("Proceed?");
        let question = Interaction::Question {
            question: &question,
        };
        interactions
            .resolve_with(SESSION, "codex", question, None)
            .await
    });
    let id = pending_id(&db).await?;
    assert_eq!(
        stored(&db, id).await?,
        (
            "ask_user".into(),
            "codex".into(),
            None,
            json!({"question": "Proceed?"}),
            300
        )
    );
    let response = json!({"answers": {"q": "yes"}});
    assert!(
        db.store
            .resolve(id, "answer", Some(response.clone()))
            .await?
    );
    assert_eq!(
        held.await??,
        json!({"decision": "answer", "response": response})
    );
    assert_eq!(connections.published(), Vec::new());
    Ok(())
}

/// Row 4, Python :123-145: a refused publish leaves the tool held until it is answered.
#[tokio::test]
async fn serial_db_refused_publish_leaves_the_tool_held() -> Result<()> {
    let db = Fixture::new().await?;
    let held = hold_tool(&interactions(&db, &Connections::new(true)));
    let id = pending_id(&db).await?;
    assert!(db.store.resolve(id, "deny", None).await?);
    assert_eq!(held.await??, json!({"decision": "deny", "response": null}));
    Ok(())
}

/// Row 5: a store failure is an error for the lane, never an answer, and publishes nothing. The
/// whole error chain is fixed text, with no database cause.
#[tokio::test]
async fn serial_db_store_failure_is_an_error_and_publishes_nothing() -> Result<()> {
    let db = Fixture::new().await?;
    db.admin
        .batch_execute("DROP TABLE pending_interactions CASCADE")
        .await?;
    let connections = Connections::new(false);
    let interactions = interactions(&db, &connections);
    let held = hold_tool(&interactions).await?;
    assert_eq!(
        held.map_err(|error| format!("{error:#}")),
        Err("pending interaction could not be stored".into())
    );
    let count = interactions.pending_count(SESSION).await;
    assert_eq!(
        count.map_err(|error| format!("{error:#}")),
        Err("pending interactions could not be counted".into())
    );
    assert_eq!(connections.published(), Vec::new());
    Ok(())
}

/// Python :171: the lane's limit reads the session's pending rows of every kind.
#[tokio::test]
async fn serial_db_pending_count_is_the_stores() -> Result<()> {
    let db = Fixture::new().await?;
    db.create(SESSION, "tool", 300).await?;
    db.create(SESSION, "ask_user", 300).await?;
    let interactions = interactions(&db, &Connections::new(false));
    assert_eq!(interactions.pending_count(SESSION).await?, 2);
    Ok(())
}

/// N4: no terminal question is asked, and no row is stored for one.
#[tokio::test]
async fn serial_db_terminal_question_is_never_asked() -> Result<()> {
    let db = Fixture::new().await?;
    let interactions = interactions(&db, &Connections::new(false));
    let admission = HoldAdmission {
        authority: None,
        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
        write_timeout: Duration::from_secs(5),
    };
    for hook in [Hook::Permission, Hook::AfterTool] {
        let answer = interactions
            .terminal_question(SESSION, hook, "call-1", &Map::new(), admission)
            .await?;
        assert_eq!(answer, None);
    }
    assert_eq!(db.store.count_pending(SESSION).await?, 0);
    Ok(())
}

/// R-X1: the lane and the extension share one store, and the rows an earlier process left
/// pending are expired once and handed to the caller.
#[tokio::test]
async fn serial_db_bind_shares_one_store_and_expires_leftover_rows() -> Result<()> {
    let db = Fixture::new().await?;
    let leftover = db.create(SESSION, "tool", 300).await?;
    let mut extensions = Extensions::new();
    let bound = bind(
        Arc::clone(&db.pool),
        Connections::new(false),
        Some(lookup()),
        db.turns.clone(),
        &mut extensions,
    )
    .await?
    .context("bind with a conversation lookup builds the binding")?;
    let shared = extensions
        .get::<PendingInteractionStore>()
        .context("the store is an extension")?;
    assert!(Arc::ptr_eq(&shared, &bound.interactions.store));
    assert_eq!(
        bound.expired,
        vec![PendingContext {
            id: leftover,
            session_id: SESSION,
            kind: "tool".into(),
            provider: "claude".into(),
        }]
    );
    assert_eq!(
        db.row(leftover).await?,
        ("expired".into(), Some("timeout".into()), None, true)
    );
    Ok(())
}

/// R-X2: without a conversation lookup nothing is built or inserted and no row is touched.
#[tokio::test]
async fn serial_db_bind_without_a_lookup_touches_nothing() -> Result<()> {
    let db = Fixture::new().await?;
    let live = db.create(SESSION, "tool", 300).await?;
    // A reducer of its own: the fixture's records the create above.
    let turns = RecordingTurns::new();
    let mut extensions = Extensions::new();
    let bound = bind(
        Arc::clone(&db.pool),
        Connections::new(false),
        None,
        turns.clone(),
        &mut extensions,
    )
    .await;
    assert!(
        matches!(bound, Ok(None)),
        "unconfigured is Ok(None), distinct from a failed expiry"
    );
    assert!(extensions.get::<PendingInteractionStore>().is_none());
    assert_eq!(db.row(live).await?, ("pending".into(), None, None, false));
    assert_eq!(
        turns.calls(),
        Vec::new(),
        "an unbound startup writes no turn wait"
    );
    Ok(())
}

/// Named difference N-27031-1 (#26936 item 13, ruling 333d181e): Python _app_lifecycle.py:127-131
/// still binds after a failed startup expiry. The native bind fails closed: the error returns
/// before the store is inserted or any binding exists, so nothing is published.
#[tokio::test]
async fn serial_db_bind_refuses_after_a_failed_startup_expiry() -> Result<()> {
    let db = Fixture::new().await?;
    db.admin
        .batch_execute("DROP TABLE pending_interactions CASCADE")
        .await?;
    let mut extensions = Extensions::new();
    let bound = bind(
        Arc::clone(&db.pool),
        Connections::new(false),
        Some(lookup()),
        db.turns.clone(),
        &mut extensions,
    )
    .await;
    assert!(
        matches!(bound, Err(StartupExpiryFailed)),
        "a failed expiry is an error, never a binding"
    );
    assert!(
        extensions.get::<PendingInteractionStore>().is_none(),
        "a failed expiry publishes no store"
    );
    Ok(())
}

/// Item 3, daemon startup through `bind`, Python pending_interactions.py:385-404: a row an
/// earlier process left pending is expired, reported, and its turn wait abandoned with the row's
/// own session and provider.
#[tokio::test]
async fn serial_db_startup_through_bind_abandons_leftover_turn_waits() -> Result<()> {
    let db = Fixture::new().await?;
    let leftover = db.create(SESSION, "tool", 300).await?;
    // The new process's reducer: the fixture's records the earlier process's create.
    let turns = RecordingTurns::new();
    let mut extensions = Extensions::new();
    let bound = bind(
        Arc::clone(&db.pool),
        Connections::new(false),
        Some(lookup()),
        turns.clone(),
        &mut extensions,
    )
    .await?
    .context("bind with a conversation lookup builds the binding")?;
    assert_eq!(
        bound.expired.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![leftover]
    );
    assert_eq!(
        db.row(leftover).await?,
        ("expired".into(), Some("timeout".into()), None, true)
    );
    assert_eq!(
        turns.calls(),
        vec![TurnCall::Resolve {
            session: SESSION,
            token: leftover.to_string(),
            resolution: gobby_agents::turn::WaitResolution::Abandoned,
            source: "pending_interaction:claude".into(),
            request_id: Some(leftover.to_string()),
        }]
    );
    Ok(())
}
