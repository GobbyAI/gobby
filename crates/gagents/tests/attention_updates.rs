use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use chrono::Utc;
use gobby_agents::attention::{AttentionState, AttentionStore, AttentionTransition};
use gobby_agents::attention_family::AttentionFamily;
use gobby_agents::host::{
    AttentionAnswer, AttentionHost, NodeComposer, ResponseTargetError, ResponseTerminal,
    ResponseWrite, WakeEffect, WakeState, WakeTerminal,
};
use gobby_core::admission::{Admission, Caller, Confinement};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio_postgres::NoTls;
use uuid::Uuid;

const USER: Uuid = Uuid::from_u128(1);
const MACHINE: Uuid = Uuid::from_u128(2);
const PROJECT: Uuid = Uuid::from_u128(101);
const SESSION: Uuid = Uuid::from_u128(201);
const PROMPT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SUPERSEDED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn operator() -> Admission {
    Admission::Admitted(Caller::ApiKey {
        user_id: USER.to_string(),
        machine_id: MACHINE.to_string(),
        key_id: Uuid::from_u128(3).to_string(),
    })
}

fn confined(project: Uuid) -> Admission {
    Admission::Admitted(Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: project.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    }))
}

async fn post(
    family: &AttentionFamily,
    action: &str,
    admission: Option<Admission>,
    payload: Value,
) -> Result<(StatusCode, Value)> {
    post_entry(
        family,
        &format!("session:{SESSION}"),
        action,
        admission,
        payload,
    )
    .await
}

async fn post_entry(
    family: &AttentionFamily,
    entry: &str,
    action: &str,
    admission: Option<Admission>,
    payload: Value,
) -> Result<(StatusCode, Value)> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/attention/{entry}/{action}"))
        .header("content-type", "application/json")
        .header("x-gobby-user-id", USER.to_string())
        .header("x-gobby-project-id", PROJECT.to_string())
        .body(Body::from(serde_json::to_vec(&payload)?))?;
    if let Some(admission) = admission {
        request.extensions_mut().insert(admission);
    }
    let route: &dyn RouteFamily<()> = family;
    let response = route
        .serve_claim(&(), SocketAddr::from(([127, 0, 0, 1], 8080)), request)
        .await
        .expect_err("attention update must be answered by the native family fixture");
    let status = response.status();
    let payload = serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await?)?;
    Ok((status, payload))
}

#[tokio::test]
async fn metadata_requires_verified_admission() -> Result<()> {
    let family = AttentionFamily::new(None);
    let payload = json!({"text": "working", "ttl_ms": 1000});
    let (status, _) = post(&family, "metadata", None, payload.clone()).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let (status, _) = post(
        &family,
        "metadata",
        Some(Admission::Unauthenticated),
        payload,
    )
    .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn seen_reports_unavailable_for_an_admitted_caller_without_a_store() -> Result<()> {
    let (status, payload) = post(
        &AttentionFamily::new(None),
        "seen",
        Some(operator()),
        json!({"attention_id": "episode"}),
    )
    .await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        payload,
        json!({"detail": {"code": "attention_unavailable"}})
    );
    Ok(())
}

#[tokio::test]
async fn respond_reports_unavailable_for_an_admitted_caller_without_a_store() -> Result<()> {
    let (status, payload) = post(
        &AttentionFamily::new(None),
        "respond",
        Some(operator()),
        json!({"attention_id": "episode", "fingerprint": PROMPT, "answer": {"option": 1}}),
    )
    .await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        payload,
        json!({"detail": {"code": "attention_unavailable"}})
    );
    Ok(())
}

async fn seeded_store() -> Result<(Arc<AttentionStore>, RunDatabase)> {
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
                Ok(())
            },
        )
    })
    .await??;
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    tokio::spawn(connection);
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                ('{USER}', 'updates@example.test', 'Fixture', 'fixture');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES
                ('{MACHINE}', 'attention-updates-test', '{USER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'fixture');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES
                ('{SESSION}', 'update-target', '{MACHINE}', 'codex', '{PROJECT}', 'idle');"
        ))
        .await?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-attention-updates-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    Ok((
        Arc::new(AttentionStore::new(
            pool,
            || (Utc::now(), Instant::now()),
            |_| Box::pin(async {}),
        )),
        database,
    ))
}

async fn seed_episode(store: &AttentionStore) -> Result<AttentionState> {
    let session_id = SESSION.to_string();
    let entry_id = format!("session:{session_id}");
    Ok(store
        .transition(AttentionTransition {
            entry_id: &entry_id,
            session_id: Some(&session_id),
            state: Some("blocked"),
            reason: Some("question"),
            kind: Some("actionable"),
            fingerprint: Some(PROMPT),
            ..AttentionTransition::default()
        })
        .await?
        .current
        .expect("seeded attention episode"))
}

#[tokio::test]
async fn metadata_sets_the_scoped_entry_and_advances_the_cursor() -> Result<()> {
    let (store, _database) = seeded_store().await?;
    let family = AttentionFamily::new(Some(Arc::clone(&store)));
    let before = store.snapshot().await?;
    let (status, body) = post(
        &family,
        "metadata",
        Some(operator()),
        json!({"text": "working", "ttl_ms": 30000}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "updated");
    assert_eq!(body["entry_id"], format!("session:{SESSION}"));
    assert_eq!(body["metadata"]["text"], "working");
    let after = store.snapshot().await?;
    assert_eq!(after.seq, before.seq + 1);
    Ok(())
}

#[tokio::test]
async fn metadata_accepts_an_unpublished_session_and_an_opaque_entry() -> Result<()> {
    let (store, _database) = seeded_store().await?;
    let family = AttentionFamily::new(Some(Arc::clone(&store)));
    let before = store.snapshot().await?;
    let unpublished = Uuid::new_v4();
    for (raw, decoded) in [
        (
            format!("session%3A{unpublished}"),
            format!("session:{unpublished}"),
        ),
        (
            "phase%3Aqueued+ready&view=local".to_owned(),
            "phase:queued+ready&view=local".to_owned(),
        ),
    ] {
        let (status, body) = post_entry(
            &family,
            &raw,
            "metadata",
            Some(operator()),
            json!({"text": "waiting", "ttl_ms": 30000}),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["entry_id"], decoded);
        assert_eq!(
            store
                .get_metadata(&decoded)
                .await
                .expect("stored metadata")
                .text,
            "waiting"
        );
    }
    assert_eq!(store.snapshot().await?.seq, before.seq + 2);
    Ok(())
}

#[tokio::test]
async fn seen_rejects_stale_identity_and_marks_the_current_episode_once() -> Result<()> {
    let (store, _database) = seeded_store().await?;
    let family = AttentionFamily::new(Some(Arc::clone(&store)));
    let entry_id = format!("session:{SESSION}");
    let current = seed_episode(&store).await?;
    let before = store.snapshot().await?;
    let (status, payload) = post(
        &family,
        "seen",
        Some(operator()),
        json!({"attention_id": "old-episode"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload["detail"]["code"], "stale_episode");
    assert_eq!(store.snapshot().await?.seq, before.seq);

    for _ in 0..2 {
        let (status, payload) = post(
            &family,
            "seen",
            Some(operator()),
            json!({"attention_id": current.attention_id}),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload, json!({"status": "seen", "entry_id": entry_id}));
    }

    let after = store.snapshot().await?;
    assert_eq!(after.seq, before.seq + 1);
    Ok(())
}

#[tokio::test]
async fn confined_browser_cannot_use_attention_posts_even_in_its_project() -> Result<()> {
    let (store, _database) = seeded_store().await?;
    let family = AttentionFamily::new(Some(Arc::clone(&store)));
    let current = seed_episode(&store).await?;
    let before = store.snapshot().await?;
    for (action, payload) in [
        ("metadata", json!({"text": "working", "ttl_ms": 30000})),
        ("seen", json!({"attention_id": current.attention_id})),
        (
            "respond",
            json!({
                "attention_id": current.attention_id,
                "fingerprint": PROMPT,
                "answer": {"option": 1},
            }),
        ),
    ] {
        let (status, _) = post(&family, action, Some(confined(PROJECT)), payload).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action}");
    }
    assert_eq!(store.snapshot().await?.seq, before.seq);
    Ok(())
}

#[tokio::test]
async fn respond_rechecks_the_fingerprint_before_any_episode_mutation() -> Result<()> {
    let (store, _database) = seeded_store().await?;
    let family = AttentionFamily::new(Some(Arc::clone(&store)));
    let current = seed_episode(&store).await?;
    let before = store.snapshot().await?;
    let (status, payload) = post(
        &family,
        "respond",
        Some(operator()),
        json!({
            "attention_id": current.attention_id,
            "fingerprint": SUPERSEDED,
            "answer": {"option": 1},
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload["detail"]["code"], "stale_episode");
    assert_eq!(payload["detail"]["fingerprint"], PROMPT);
    assert_eq!(store.snapshot().await?.seq, before.seq);
    Ok(())
}

struct ResponseFixture {
    store: Arc<AttentionStore>,
    remote: bool,
    writes: AtomicUsize,
}

impl AttentionHost for ResponseFixture {
    fn response_terminal<'a>(
        &'a self,
        entry: &'a AttentionState,
        caller: &'a Caller,
    ) -> BoxFut<'a, Result<Box<dyn ResponseTerminal + 'a>, ResponseTargetError>> {
        Box::pin(async move {
            assert_eq!(entry.entry_id, format!("session:{SESSION}"));
            if !matches!(caller, Caller::ApiKey { user_id, .. } if user_id == &USER.to_string()) {
                return Err(ResponseTargetError::MachineNotOwned);
            }
            Ok(Box::new(self) as Box<dyn ResponseTerminal>)
        })
    }

    fn wake_state(&self, _: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        panic!("respond must not read wake state")
    }

    fn lock_terminal<'a>(&'a self, _: &'a str) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        panic!("respond must use the response terminal guard")
    }

    fn node_composer<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, NodeComposer> {
        panic!("respond must not read the wake composer")
    }

    fn wake_sdk<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, WakeEffect> {
        panic!("respond must not wake an SDK session")
    }

    fn record_wake(&self, _: Uuid, _: chrono::DateTime<Utc>) -> BoxFut<'_, ()> {
        panic!("respond must not record a wake")
    }
}

impl ResponseTerminal for &ResponseFixture {
    fn is_remote(&self) -> bool {
        self.remote
    }

    fn fingerprint(&self) -> BoxFut<'_, Result<String, ResponseTargetError>> {
        assert!(!self.remote, "remote response must not capture locally");
        Box::pin(async { Ok(PROMPT.to_owned()) })
    }

    fn write<'a>(
        &'a self,
        action_key: &'a str,
        fingerprint: &'a str,
        answer: &'a AttentionAnswer,
    ) -> BoxFut<'a, ResponseWrite> {
        Box::pin(async move {
            assert!(action_key.starts_with("attention-respond:"));
            assert_eq!(fingerprint, PROMPT);
            assert_eq!(answer, &AttentionAnswer::Text("go ahead".to_owned()));
            let snapshot = self.store.snapshot().await.expect("write-time snapshot");
            let blocked = snapshot
                .states
                .iter()
                .any(|state| state.state.as_deref() == Some("blocked"));
            assert_eq!(
                blocked, self.remote,
                "remote writes before clear; local after"
            );
            self.writes.fetch_add(1, Ordering::Relaxed);
            ResponseWrite::Delivered
        })
    }

    fn redetect(&self) -> BoxFut<'_, ()> {
        panic!("a successful response must not redetect")
    }
}

#[tokio::test]
async fn concurrent_respond_writes_once_in_each_hosts_clear_order() -> Result<()> {
    let (store, _database) = seeded_store().await?;
    for remote in [false, true] {
        let current = seed_episode(&store).await?;
        let host = Arc::new(ResponseFixture {
            store: Arc::clone(&store),
            remote,
            writes: AtomicUsize::new(0),
        });
        let family =
            AttentionFamily::new(Some(Arc::clone(&store))).with_attention_host(host.clone());
        let body = json!({"attention_id": current.attention_id, "fingerprint": PROMPT, "answer": {"text": "go ahead"}});
        let wrong_owner = Admission::Admitted(Caller::Browser {
            user_id: Uuid::from_u128(999).to_string(),
        });
        let (status, refused) = post(&family, "respond", Some(wrong_owner), body.clone()).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(refused["detail"]["code"], "machine_not_owned");
        assert_eq!(host.writes.load(Ordering::Relaxed), 0);
        let (first, second) = tokio::join!(
            post(&family, "respond", Some(operator()), body.clone()),
            post(&family, "respond", Some(operator()), body),
        );
        let replies = [first?, second?];
        assert_eq!(
            replies
                .iter()
                .filter(|(status, _)| *status == StatusCode::OK)
                .count(),
            1
        );
        assert_eq!(
            replies
                .iter()
                .filter(|(status, _)| *status == StatusCode::CONFLICT)
                .count(),
            1
        );
        assert_eq!(host.writes.load(Ordering::Relaxed), 1);
    }
    Ok(())
}

#[tokio::test]
async fn seen_rechecks_episode_identity_after_waiting_for_the_row_lock() -> Result<()> {
    let (store, database) = seeded_store().await?;
    let family = AttentionFamily::new(Some(Arc::clone(&store)));
    let current = seed_episode(&store).await?;
    let before = store.snapshot().await?;
    let (mut client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    tokio::spawn(connection);
    let tx = client.transaction().await?;
    let replacement = Uuid::new_v4().to_string();
    tx.execute(
        "UPDATE attention_states SET attention_id = $2, fingerprint = 'replacement' WHERE entry_id = $1",
        &[&current.entry_id, &replacement],
    )
    .await?;

    let mark_seen = post(
        &family,
        "seen",
        Some(operator()),
        json!({"attention_id": current.attention_id}),
    );
    tokio::pin!(mark_seen);
    let blocked_by_fixture = async {
        loop {
            let row = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                    &[],
                )
                .await?;
            if row.get::<_, bool>(0) {
                return Ok::<_, tokio_postgres::Error>(());
            }
        }
    };
    tokio::select! {
        result = &mut mark_seen => panic!("seen returned before the replacement committed: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), blocked_by_fixture) => result??,
    }
    tx.commit().await?;

    let (status, payload) = mark_seen.await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(payload["detail"]["code"], "stale_episode");
    assert_eq!(payload["detail"]["attention_id"], replacement);
    let after = store.snapshot().await?;
    assert_eq!(after.seq, before.seq);
    assert!(after.states[0].seen_at.is_none());
    Ok(())
}
