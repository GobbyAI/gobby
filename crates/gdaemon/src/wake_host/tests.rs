//! The native attention host against hub rows, in a migrated run database of the isolated
//! test hub, at parity with Python's live-wake inputs (events/wake.py:531-671, 954-990).

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use gobby_agents::host::{AttentionHost, NodeComposer, WakeEffect, WakeRoute, WakeState};
use gobby_agents::messaging::wake::{
    LiveWake, LiveWakeDispatcher, WAKE_PROMPT, WakeMethod, WakeRequest, WebChatWake,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::mutate::StatusSink;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{NativeAttentionHost, NativeWebChatWake, TerminalHandles};

const USER: Uuid = Uuid::from_u128(0x2703_0000_0000_4000_8000_0000_0000_0001);
pub(super) const LOCAL: Uuid = Uuid::from_u128(0x2703_0000_0000_4000_8000_0000_0000_0002);
pub(super) const NODE: Uuid = Uuid::from_u128(0x2703_0000_0000_4000_8000_0000_0000_0003);
pub(super) const PROJECT: Uuid = Uuid::from_u128(0x2703_0000_0000_4000_8000_0000_0000_0004);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x2703_0000_0000_4000_8000_0000_0000_0005);
const ATTEMPT: &str = "0123456789abcdef0123456789abcdef";

pub(super) fn id(n: u128) -> Uuid {
    Uuid::from_u128(0x2703_0000_0000_4000_8000_0000_0001_0000 + n)
}

/// The status effects a host sent.
#[derive(Clone, Default)]
pub(super) struct Sent(Arc<StdMutex<Vec<StatusEffects>>>);

impl Sent {
    pub(super) fn sink(&self) -> StatusSink {
        let sent = Arc::clone(&self.0);
        Arc::new(move |effects| sent.lock().unwrap().push(effects))
    }

    pub(super) fn take(&self) -> Vec<StatusEffects> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

pub(super) struct Hub {
    _database: RunDatabase,
    pub(super) pool: Arc<Pool>,
    pub(super) host: NativeAttentionHost,
    pub(super) sent: Sent,
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-wake-host-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

impl Hub {
    async fn new() -> Result<Self> {
        Self::with(|_| None).await
    }

    /// A hub whose host gets the terminal services `terminal` builds over its pool.
    pub(super) async fn with(
        terminal: impl FnOnce(&Arc<Pool>) -> Option<TerminalHandles>,
    ) -> Result<Self> {
        Self::with_schema("", terminal).await
    }

    pub(super) async fn with_schema(
        fixture_sql: &'static str,
        terminal: impl FnOnce(&Arc<Pool>) -> Option<TerminalHandles>,
    ) -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    if !fixture_sql.is_empty() {
                        client.batch_execute(fixture_sql)?;
                    }
                    Ok(())
                },
            )
        })
        .await??;
        let pool = pool(database.url())?;
        pool.get()
            .await?
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) VALUES
                     ('{USER}', 'wake-host@example.test', 'Fixture', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id) VALUES
                     ('{LOCAL}', 'wake-local', '{USER}'), ('{NODE}', 'wake-node', '{USER}');
                 INSERT INTO projects (id, name) VALUES
                     ('{PROJECT}', 'wake-home'), ('{OTHER_PROJECT}', 'wake-away');"
            ))
            .await?;
        let sent = Sent::default();
        let host = NativeAttentionHost::new(Arc::clone(&pool), LOCAL, terminal(&pool), sent.sink());
        Ok(Self {
            _database: database,
            pool,
            host,
            sent,
        })
    }

    /// One `sessions` row on this machine in PROJECT.
    pub(super) async fn session(
        &self,
        session: Uuid,
        status: &str,
        depth: i32,
        session_type: &str,
        terminal_context: Option<Value>,
    ) -> Result<()> {
        let seq = i32::try_from(session.as_u128() & 0xffff)?;
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                     status, agent_depth, session_type, terminal_context)
                 VALUES ($1, $2, $3, 'codex', $4, $5, $6, $7, $8, $9)",
                &[
                    &session,
                    &format!("wake-{session}"),
                    &LOCAL,
                    &PROJECT,
                    &seq,
                    &status,
                    &depth,
                    &session_type,
                    &terminal_context,
                ],
            )
            .await?;
        Ok(())
    }

    /// One native terminal row, bound to `session` when given. A pending row has no locator
    /// or host epoch yet (`terminals_pending_has_no_identity`).
    pub(super) async fn terminal(
        &self,
        terminal: Uuid,
        machine: Uuid,
        project: Uuid,
        state: &str,
        session: Option<Uuid>,
    ) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                     project_id, session_id, locator, locator_key, host_epoch)
                 VALUES ($1, 'native', 'gobby', $2, $3, $4, $5, $6,
                     CASE WHEN $2 <> 'pending' THEN jsonb_build_object('host_terminal_id', $3::text) END,
                     CASE WHEN $2 <> 'pending' THEN 'native:fixture:' || $3 END,
                     CASE WHEN $2 <> 'pending' THEN 'fixture' END)",
                &[
                    &terminal,
                    &state,
                    &format!("wake-{terminal}"),
                    &machine,
                    &project,
                    &session,
                ],
            )
            .await?;
        Ok(())
    }

    /// One message to `session`, delivered at `delivered_at` when given.
    pub(super) async fn message(
        &self,
        session: Uuid,
        delivered_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let sent_at = Utc::now() - TimeDelta::minutes(10);
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO inter_session_messages (id, from_session, to_session, content,
                     sent_at, delivered_at)
                 VALUES ($1, $2, $2, 'fixture message', $3, $4)",
                &[&Uuid::new_v4(), &session, &sent_at, &delivered_at],
            )
            .await?;
        Ok(())
    }

    async fn variables(&self, session: Uuid, variables: Value) -> Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&session, &variables],
            )
            .await?;
        Ok(())
    }

    pub(super) async fn stored_variables(&self, session: Uuid) -> Result<Option<Value>> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT variables FROM session_variables WHERE session_id = $1",
                &[&session],
            )
            .await?;
        Ok(row.map(|row| row.get(0)))
    }

    /// A compact receipt: `handoff` delivered by `attempt` to `session`.
    async fn compact_receipt(&self, session: Uuid, handoff: Uuid, attempt: &str) -> Result<()> {
        let client = self.pool.get().await?;
        client
            .execute(
                "INSERT INTO session_handoffs (id, session_id, current_state, next_steps_json,
                     rendered_markdown, content_sha256, authored_at)
                 VALUES ($1, $2, 'fixture', '[\"next\"]'::jsonb, 'fixture', repeat('0', 64),
                     now())",
                &[&handoff, &session],
            )
            .await?;
        client
            .execute(
                "INSERT INTO session_handoff_deliveries (handoff_id, attempt_id, boundary_kind,
                     continuation_session_id)
                 VALUES ($1, $2, 'compact', $3)",
                &[&handoff, &attempt, &session],
            )
            .await?;
        Ok(())
    }

    pub(super) async fn state(&self, session: Uuid) -> Result<WakeState> {
        self.host
            .wake_state(session)
            .await?
            .with_context(|| format!("no wake state for {session}"))
    }

    async fn dispatch(&self, session: Uuid, require_unread: bool) -> Result<LiveWake> {
        let request = WakeRequest {
            session,
            prompt: WAKE_PROMPT,
            require_unread,
            bypass_debounce: false,
            expected_terminal: None,
        };
        Ok(LiveWakeDispatcher::default()
            .dispatch(&self.host, &NativeWebChatWake, request)
            .await?)
    }
}

/// Python's `isoformat()` of a UTC stamp `age` ago.
fn stamp(age: TimeDelta) -> Value {
    Value::String(
        (Utc::now() - age)
            .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
            .to_string(),
    )
}

fn pending_marker(handoff: Uuid, attempt: &str, clear_session: bool) -> Value {
    json!({
        "clear_session": clear_session,
        "attempt_id": attempt,
        "handoff_record_id": handoff.to_string(),
    })
}

/// W1: status, the local route, unread mail and the turn-end handoff marker come from the rows.
#[tokio::test]
async fn wake_state_reads_status_route_unread_and_handoff_pending() -> Result<()> {
    let hub = Hub::new().await?;
    let (marked, read, terminal) = (id(1), id(2), id(3));
    hub.session(marked, "idle", 0, "terminal", None).await?;
    hub.terminal(terminal, LOCAL, PROJECT, "live", Some(marked))
        .await?;
    hub.message(marked, None).await?;
    hub.variables(
        marked,
        json!({
            "_handoff_turn_end_pending": true,
            "set_handoff_pending": pending_marker(id(9), ATTEMPT, false),
        }),
    )
    .await?;
    hub.session(read, "paused", 0, "terminal", None).await?;
    hub.message(read, Some(Utc::now() - TimeDelta::minutes(5)))
        .await?;
    hub.variables(
        read,
        json!({"_handoff_turn_end_pending": false, "set_handoff_pending": {}}),
    )
    .await?;

    let state = hub.state(marked).await?;
    assert_eq!(state.status, "idle");
    assert_eq!(state.route, WakeRoute::LocalTerminal(terminal.to_string()));
    assert!(state.unread);
    assert!(state.handoff_pending);
    assert!(!state.debounced);
    assert_eq!(state.handoff_attempt, None);

    let state = hub.state(read).await?;
    assert_eq!(state.status, "paused");
    assert_eq!(state.route, WakeRoute::Unavailable);
    assert!(!state.unread);
    assert!(!state.handoff_pending);
    assert!(hub.host.wake_state(id(99)).await?.is_none());
    Ok(())
}

/// W2: web chat first, then the bound managed terminal, then SDK for a sub-agent and nothing
/// for a depth-0 session. A pane only the terminal context names is no route; Python's
/// context fallback (storage/terminals.py:430-454) is a named difference.
#[tokio::test]
async fn wake_state_routes_like_python() -> Result<()> {
    let hub = Hub::new().await?;
    let web = id(10);
    hub.session(web, "idle", 0, "web_chat", None).await?;
    hub.terminal(id(11), LOCAL, PROJECT, "live", Some(web))
        .await?;
    let sub_agent = id(12);
    hub.session(sub_agent, "idle", 1, "terminal", None).await?;
    let lone = id(13);
    hub.session(lone, "idle", 0, "terminal", None).await?;
    let (remote, node_terminal) = (id(14), id(15));
    hub.session(remote, "idle", 0, "terminal", None).await?;
    hub.terminal(node_terminal, NODE, PROJECT, "live", Some(remote))
        .await?;
    let (named, named_terminal) = (id(16), id(17));
    hub.session(
        named,
        "idle",
        0,
        "terminal",
        Some(json!({"gobby_terminal_id": named_terminal.to_string()})),
    )
    .await?;
    hub.terminal(named_terminal, LOCAL, PROJECT, "pending", None)
        .await?;
    let (foreign, foreign_terminal) = (id(18), id(19));
    hub.session(
        foreign,
        "idle",
        0,
        "terminal",
        Some(json!({"gobby_terminal_id": foreign_terminal.to_string()})),
    )
    .await?;
    hub.terminal(foreign_terminal, LOCAL, OTHER_PROJECT, "pending", None)
        .await?;
    let exited = id(20);
    hub.session(exited, "idle", 0, "terminal", None).await?;
    hub.terminal(id(21), LOCAL, PROJECT, "exited", Some(exited))
        .await?;

    assert_eq!(hub.state(web).await?.route, WakeRoute::WebChat);
    assert_eq!(hub.state(sub_agent).await?.route, WakeRoute::Sdk);
    assert_eq!(hub.state(lone).await?.route, WakeRoute::Unavailable);
    assert_eq!(
        hub.state(remote).await?.route,
        WakeRoute::NodeTerminal {
            id: node_terminal.to_string(),
            machine_id: NODE.to_string(),
        }
    );
    assert_eq!(hub.state(named).await?.route, WakeRoute::Unavailable);
    assert_eq!(hub.state(foreign).await?.route, WakeRoute::Unavailable);
    assert_eq!(hub.state(exited).await?.route, WakeRoute::Unavailable);
    Ok(())
}

/// W3: Python's debounce (wake.py:954-977), fresh under 30 s.
#[tokio::test]
async fn debounce_matches_python() -> Result<()> {
    let hub = Hub::new().await?;
    let fresh = TimeDelta::seconds(5);
    let stale = TimeDelta::seconds(60);
    let cases = [
        // (session, stamp, undelivered, delivered after the stamp, debounced)
        (id(30), Some(stamp(fresh)), false, false, true),
        (id(31), Some(stamp(fresh)), false, true, false),
        (id(32), Some(stamp(stale)), true, false, false),
        (id(33), Some(stamp(stale)), false, false, true),
        (id(34), Some(json!("not-a-time")), true, false, false),
        (id(35), None, false, false, false),
    ];
    for (session, sent_at, undelivered, read_since, _) in &cases {
        hub.session(*session, "idle", 1, "terminal", None).await?;
        if let Some(sent_at) = sent_at {
            hub.variables(*session, json!({"live_wake_sent_at": sent_at}))
                .await?;
        }
        if *undelivered {
            hub.message(*session, None).await?;
        }
        if *read_since {
            hub.message(*session, Some(Utc::now() - TimeDelta::seconds(1)))
                .await?;
        }
    }
    for (session, sent_at, _, _, debounced) in cases {
        assert_eq!(
            hub.state(session).await?.debounced,
            debounced,
            "{sent_at:?}"
        );
    }
    Ok(())
}

/// W4: the confirmed compact attempt for an awaiting_handoff session, never for web chat,
/// a clear, another status or a missing receipt.
#[tokio::test]
async fn handoff_attempt_comes_from_the_delivered_compact_continuation() -> Result<()> {
    let hub = Hub::new().await?;
    let cases = [
        // (session, status, session_type, clear_session, receipt, confirms)
        (id(40), "awaiting_handoff", "terminal", false, true, true),
        (id(41), "awaiting_handoff", "terminal", false, false, false),
        (id(42), "awaiting_handoff", "terminal", true, true, false),
        (id(43), "idle", "terminal", false, true, false),
        (id(44), "awaiting_handoff", "web_chat", false, true, false),
    ];
    let mut expected = Vec::new();
    for (n, (session, status, session_type, clear, receipt, confirms)) in
        cases.into_iter().enumerate()
    {
        let n = u128::try_from(n)?;
        let (handoff, attempt) = (id(140 + n), format!("{:032x}", 0xa0 + n));
        hub.session(session, status, 0, session_type, None).await?;
        hub.variables(
            session,
            json!({"set_handoff_pending": pending_marker(handoff, &attempt, clear)}),
        )
        .await?;
        if receipt {
            hub.compact_receipt(session, handoff, &attempt).await?;
        }
        expected.push((session, confirms.then_some(attempt)));
    }
    for (session, attempt) in expected {
        assert_eq!(
            hub.state(session).await?.handoff_attempt,
            attempt,
            "{session}"
        );
    }
    Ok(())
}

/// W5: the wake record is Python's isoformat stamp, other variables stay, and W3 reads it back.
#[tokio::test]
async fn record_wake_writes_the_python_stamp() -> Result<()> {
    let hub = Hub::new().await?;
    let (whole, fractional, fresh) = (id(50), id(51), id(52));
    for session in [whole, fractional, fresh] {
        hub.session(session, "idle", 1, "terminal", None).await?;
    }
    hub.variables(whole, json!({"kept": 1})).await?;
    let at = Utc.with_ymd_and_hms(2025, 1, 2, 12, 34, 56).unwrap();
    hub.host.record_wake(whole, at).await;
    hub.host
        .record_wake(fractional, at + TimeDelta::microseconds(123_456))
        .await;
    hub.host.record_wake(fresh, Utc::now()).await;

    assert_eq!(
        hub.stored_variables(whole).await?,
        Some(json!({"kept": 1, "live_wake_sent_at": "2025-01-02T12:34:56+00:00"}))
    );
    assert_eq!(
        hub.stored_variables(fractional).await?,
        Some(json!({"live_wake_sent_at": "2025-01-02T12:34:56.123456+00:00"}))
    );
    assert!(hub.state(fresh).await?.debounced);
    hub.message(whole, None).await?;
    assert!(!hub.state(whole).await?.debounced);
    Ok(())
}

/// W6, a named limit: with no native store of node-reported panes, every node terminal reads
/// Unknown, Python's answer for a missing report.
#[tokio::test]
async fn node_composer_reads_unknown_without_a_native_report_store() -> Result<()> {
    let host = NativeAttentionHost::new(
        pool("postgresql://test@127.0.0.1:1/test")?,
        LOCAL,
        None,
        Sent::default().sink(),
    );
    let answer = host
        .node_composer(&id(60).to_string(), &NODE.to_string())
        .await;
    assert!(matches!(answer, NodeComposer::Unknown), "{answer:?}");
    Ok(())
}

/// W8: through the dispatcher, an idle node-terminal session with unread mail stays queued,
/// and nothing records a wake.
#[tokio::test]
async fn a_node_terminal_wake_is_withheld_end_to_end() -> Result<()> {
    let hub = Hub::new().await?;
    let session = id(80);
    hub.session(session, "idle", 0, "terminal", None).await?;
    hub.terminal(id(81), NODE, PROJECT, "live", Some(session))
        .await?;
    hub.message(session, None).await?;
    assert_eq!(
        hub.dispatch(session, true).await?,
        LiveWake::Deferred(Some(WakeMethod::Terminal), "composer_unconfirmed")
    );
    assert_eq!(hub.stored_variables(session).await?, None);
    Ok(())
}

/// W9: with no web chat registry, Python's `_web_chat_no_live_result`.
#[tokio::test]
async fn web_chat_answers_no_live_session() -> Result<()> {
    let effect = NativeWebChatWake.wake_web_chat(id(90)).await;
    assert!(
        matches!(effect, WakeEffect::Failed("no_live_web_chat_session")),
        "{effect:?}"
    );
    let hub = Hub::new().await?;
    let session = id(91);
    hub.session(session, "idle", 0, "web_chat", None).await?;
    assert_eq!(
        hub.dispatch(session, false).await?,
        LiveWake::Failed(Some(WakeMethod::WebChat), "no_live_web_chat_session")
    );
    assert_eq!(hub.stored_variables(session).await?, None);
    Ok(())
}

/// W10: SDK parity end to end (wake.py:648-671, wake_sdk.py:24-26).
#[tokio::test]
async fn sdk_routes_match_python_end_to_end() -> Result<()> {
    let hub = Hub::new().await?;
    let (open, debounced, top) = (id(100), id(101), id(102));
    hub.session(open, "idle", 1, "terminal", None).await?;
    hub.session(debounced, "idle", 1, "terminal", None).await?;
    hub.session(top, "idle", 0, "terminal", None).await?;
    let fresh = json!({"live_wake_sent_at": stamp(TimeDelta::seconds(5))});
    hub.variables(debounced, fresh.clone()).await?;
    hub.variables(top, fresh).await?;

    assert_eq!(
        hub.dispatch(open, false).await?,
        LiveWake::Failed(None, "no_live_wake_channel")
    );
    assert_eq!(hub.stored_variables(open).await?, None);
    assert_eq!(
        hub.dispatch(debounced, false).await?,
        LiveWake::Deferred(Some(WakeMethod::LiveWake), "debounced")
    );
    assert_eq!(
        hub.dispatch(top, false).await?,
        LiveWake::Failed(None, "no_live_wake_channel")
    );
    Ok(())
}
