//! The seeded hub for rows 1-5: an isolated run database with Python-shaped rows (D19), the
//! door's pool, and the reads each row compares.

use std::time::Duration;

use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_test_support::database::RunDatabase;

use super::*;

/// The seeded hub: the run database, a direct client, the door's pool and a temporary home.
/// Fields drop in order, so the pool closes before the run database is torn down.
pub(super) struct Hub {
    pool: Arc<Pool>,
    client: postgres::Client,
    home: tempfile::TempDir,
    _run: RunDatabase,
}

pub(super) fn paged_component(number: usize) -> Value {
    let text = format!("synthetic briefing page {number}");
    let mut component = json!({
        "id": page(number, 3),
        "text": text,
        "message_ids": [],
        "parts": [["briefing", text]],
    });
    if number == 3 {
        component["message_ids"] = json!([FIRST_MESSAGE]);
        component["staged_effects"] = json!({"append_set_variables": {"seen": ["briefing"]}});
    }
    component
}

fn plain_component(id: &str) -> Value {
    json!({"id": id, "text": format!("synthetic {id}"), "message_ids": []})
}

/// The Grok queues: three pages of one briefing and a solo component, one turn component,
/// and a legacy delivery that also carries the solo component.
pub(super) fn grok_variables() -> Value {
    json!({
        "grok_pending_briefing": [
            paged_component(1),
            paged_component(2),
            paged_component(3),
            plain_component(SOLO),
        ],
        "grok_pending_turn_context": [plain_component(KEPT_TURN)],
        "grok_pending_delivery": {
            "envelope_id": LEGACY_ENVELOPE,
            "components": [plain_component(SOLO), plain_component(KEPT_STARTUP)],
        },
        "synthetic_unrelated": "kept",
    })
}

/// Receipt effects as `hooks/receipt_effects.py:173-201` reads them.
fn staged(grok_ids: &[String], message_ids: &[&str]) -> Value {
    json!({
        "session_id": NODE_SESSION,
        "grok_context_ids": grok_ids,
        "pending_message_ids": message_ids,
        "pending_message_session_id": NODE_SESSION,
    })
}

fn seed(hub: &mut Hub) {
    let variables = grok_variables().to_string();
    let carried = staged(&[page(1, 3), page(2, 3), SOLO.to_owned()], &[FIRST_MESSAGE]).to_string();
    let single = staged(&[], &[SECOND_MESSAGE]).to_string();
    let acknowledged = staged(&[], &[SECOND_MESSAGE]).to_string();
    hub.client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{USER}', 'node-hooks@example.test', 'Synthetic', 'synthetic'); \
             INSERT INTO machines (id, hostname, owner_user_id) VALUES \
                 ('{HUB_MACHINE}', 'synthetic-hub', '{USER}'), \
                 ('{NODE_MACHINE}', 'synthetic-node', '{USER}'), \
                 ('{FOREIGN_MACHINE}', 'synthetic-foreign', '{USER}'); \
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'node-hooks-synthetic'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   seq_num) VALUES \
                 ('{NODE_SESSION}', 'ext-node', '{NODE_MACHINE}', 'grok', '{PROJECT}', \
                  'active', 1), \
                 ('{SENDER_SESSION}', 'ext-sender', '{NODE_MACHINE}', 'claude', '{PROJECT}', \
                  'active', 2), \
                 ('{FOREIGN_SESSION}', 'ext-foreign', '{FOREIGN_MACHINE}', 'grok', \
                  '{PROJECT}', 'active', 3); \
             INSERT INTO session_variables (session_id, variables) VALUES \
                 ('{NODE_SESSION}', '{variables}'::jsonb); \
             INSERT INTO inter_session_messages (id, from_session, to_session, content, \
                                                 sent_at) VALUES \
                 ('{FIRST_MESSAGE}', '{SENDER_SESSION}', '{NODE_SESSION}', 'first', now()), \
                 ('{SECOND_MESSAGE}', '{SENDER_SESSION}', '{NODE_SESSION}', 'second', now()), \
                 ('{UNLISTED_MESSAGE}', '{SENDER_SESSION}', '{NODE_SESSION}', 'unlisted', \
                  now()); \
             INSERT INTO hook_receipt_effects (receipt_id, original_envelope_id, \
                 current_envelope_id, session_id, delivery_generation, state, staged_payload, \
                 transition_at) VALUES \
                 ('{CARRIED_RECEIPT}', '{ORIGINAL_ENVELOPE}', '{CARRYING_ENVELOPE}', \
                  '{NODE_SESSION}', 2, 'prepared', '{carried}'::jsonb, now()), \
                 ('{SINGLE_RECEIPT}', '{SINGLE_ENVELOPE}', '{SINGLE_ENVELOPE}', \
                  '{NODE_SESSION}', 1, 'prepared', '{single}'::jsonb, now()), \
                 ('{FOREIGN_RECEIPT}', 'n-foreign', 'n-foreign', '{FOREIGN_SESSION}', 1, \
                  'prepared', '{{}}'::jsonb, now()), \
                 ('{TERMINAL_RECEIPT}', 'n-terminal', 'n-terminal', '{NODE_SESSION}', 1, \
                  'terminal-undelivered', '{{}}'::jsonb, now() - interval '1 hour'), \
                 ('{ACKNOWLEDGED_RECEIPT}', 'n-acknowledged', 'n-acknowledged', \
                  '{NODE_SESSION}', 1, 'acknowledged', '{acknowledged}'::jsonb, now());"
        ))
        .expect("seed the hub rows");
}

/// A seeded hub, or `None` after printing a skip line when no test database URL is set.
pub(super) fn hub() -> Option<Hub> {
    let run = crate::fixture_database::ready_database()?;
    let client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    let pool = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-hooks-node-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a pool"),
    );
    let home = tempfile::tempdir().expect("a temporary home");
    std::fs::create_dir_all(home.path().join("hooks/inbox/processed")).expect("the inbox");
    std::fs::write(home.path().join("machine_id"), HUB_MACHINE).expect("the hub machine id");
    let mut hub = Hub {
        pool,
        client,
        home,
        _run: run,
    };
    seed(&mut hub);
    Some(hub)
}

impl Hub {
    pub(super) fn door(&self, keys: &Arc<Keys>, browser: Option<&Arc<BrowserTestingRegistry>>) -> FrontDoor {
        hub_door(
            self.home.path(),
            Arc::clone(&self.pool),
            Arc::clone(keys),
            browser,
        )
    }

    /// Every receipt's state and generation, by id.
    pub(super) fn receipts(&mut self) -> Value {
        let rows = self
            .client
            .query(
                "SELECT receipt_id::text, state, delivery_generation \
                 FROM hook_receipt_effects ORDER BY receipt_id",
                &[],
            )
            .expect("read the receipts");
        let mut out = serde_json::Map::new();
        for row in rows {
            let generation: i32 = row.get(2);
            out.insert(row.get(0), json!([row.get::<_, String>(1), generation]));
        }
        Value::Object(out)
    }

    pub(super) fn receipt(&mut self, id: &str) -> Value {
        self.receipts()[id].clone()
    }

    /// The node session's stored variables, parsed from their text.
    pub(super) fn variables(&mut self) -> Value {
        let row = self
            .client
            .query_one(
                "SELECT variables::text FROM session_variables \
                 WHERE session_id = $1::text::uuid",
                &[&NODE_SESSION],
            )
            .expect("read the variables");
        serde_json::from_str(&row.get::<_, String>(0)).expect("variables JSON")
    }

    /// The ids of the delivered messages, in id order.
    pub(super) fn delivered(&mut self) -> Value {
        let rows = self
            .client
            .query(
                "SELECT id::text FROM inter_session_messages \
                 WHERE delivered_at IS NOT NULL ORDER BY id",
                &[],
            )
            .expect("read the messages");
        json!(rows.iter().map(|row| row.get::<_, String>(0)).collect::<Vec<_>>())
    }

    /// Everything a refused request must leave untouched.
    pub(super) fn snapshot(&mut self) -> Value {
        json!({
            "receipts": self.receipts(),
            "variables": self.variables(),
            "delivered": self.delivered(),
        })
    }

    /// Overwrite one stored variable through SQL.
    pub(super) fn set_variable(&mut self, name: &str, value: &Value) {
        let text = value.to_string();
        self.client
            .execute(
                "UPDATE session_variables SET variables = jsonb_set(variables, ARRAY[$1::text], \
                 $2::text::jsonb) WHERE session_id = $3::text::uuid",
                &[&name, &text, &NODE_SESSION],
            )
            .expect("write one variable");
    }
}

fn ids(queue: &Value) -> Value {
    json!(
        queue
            .as_array()
            .map(|items| items.iter().map(|item| item["id"].clone()).collect::<Vec<_>>())
    )
}

/// The ids left in both queues and the legacy delivery.
pub(super) fn queue_ids(variables: &Value) -> Value {
    json!({
        "briefing": ids(&variables["grok_pending_briefing"]),
        "turn_context": ids(&variables["grok_pending_turn_context"]),
        "delivery": ids(&variables["grok_pending_delivery"]["components"]),
    })
}

pub(super) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

pub(super) fn keys() -> Arc<Keys> {
    Arc::new(Keys {
        calls: AtomicUsize::new(0),
    })
}

pub(super) fn peer() -> SocketAddr {
    PEER.parse().expect("the peer address")
}

/// Send one request through `door`, blocking on its answer. Database reads stay outside the
/// runtime.
pub(super) fn send(runtime: &tokio::runtime::Runtime, door: &FrontDoor, request: Request<Body>) -> Value {
    runtime.block_on(async { observe(door.handle(request, peer(), false).await).await })
}
