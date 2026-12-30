use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use gobby_chat::session_create::SessionCreateRoute;
use gobby_chat::ws_observe::{CliDelivery, FallbackContext, ObservedSessionType};
use gobby_core::admission::{Admission, Confinement};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_terminals::control::{ControlError, Inventory};
use gobby_terminals::repository::session_binding::BindOutcome;
use gobby_terminals::repository::{RepositoryError, session_binding};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use serde_json::json;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio_tungstenite::tungstenite::Message;

use super::*;
use crate::chat_hosts::session_create::NativeSessionCreate;
use crate::session_terminals::{ExpiryControl, ExpiryHost, SessionTerminals};
use crate::websocket::broker::{Batch, ConnectionId};
use crate::websocket::subscriptions::EntryMode;

const USER: Uuid = Uuid::from_u128(0x74180000000040008000000000000001);
const LOCAL: Uuid = Uuid::from_u128(0x74180000000040008000000000000002);
const REMOTE: Uuid = Uuid::from_u128(0x74180000000040008000000000000003);
const PROJECT: Uuid = Uuid::from_u128(0x74180000000040008000000000000004);
const FOREIGN: Uuid = Uuid::from_u128(0x74180000000040008000000000000005);
const SOURCE: Uuid = Uuid::from_u128(0x74180000000040008000000000000006);
const EXISTING: Uuid = Uuid::from_u128(0x74180000000040008000000000000007);
const OTHER: Uuid = Uuid::from_u128(0x74180000000040008000000000000008);
const FOREIGN_TERMINAL: Uuid = Uuid::from_u128(0x74180000000040008000000000000009);
const POLICY: &str = "fixture-active-web-policy";
const DEPLOYMENT: &str = "chat-observe-test";

#[derive(Clone, Copy, Default)]
enum Release {
    #[default]
    Confirmed,
    Unconfirmed,
    OwnerChanged,
}

struct ScriptedTerminal {
    pool: Arc<Pool>,
    releases: AtomicUsize,
    release: std::sync::Mutex<Release>,
    deliveries: AtomicUsize,
}

impl ObserveTerminal for ScriptedTerminal {
    fn release<'a>(
        &'a self,
        source: &'a SessionRow,
        _: &'a FenceCapture,
    ) -> BoxFut<'a, Result<Option<Terminal>, ObserveError>> {
        Box::pin(async move {
            self.releases.fetch_add(1, Ordering::SeqCst);
            let outcome = *self.release.lock().expect("release script");
            let client = self.pool.get().await.map_err(|_| unavailable())?;
            let row = client
                .query_one(
                    "SELECT session_type FROM sessions WHERE id = $1",
                    &[&source.id],
                )
                .await
                .map_err(|_| unavailable())?;
            assert_eq!(
                row.get::<_, String>(0),
                "terminal",
                "release precedes conversion"
            );
            if matches!(outcome, Release::OwnerChanged) {
                client
                    .execute(
                        "UPDATE sessions SET machine_id = $1 WHERE id = $2",
                        &[&REMOTE, &source.id],
                    )
                    .await
                    .map_err(|_| unavailable())?;
            }
            if matches!(outcome, Release::Unconfirmed) {
                return Ok(None);
            }
            client
                .execute(
                    "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                    project_id, session_id, locator, locator_key, host_epoch, process)
                 VALUES ($1, 'native', 'gobby', 'exited', 'observe-scripted', $2, $3, $4,
                    '{\"host_terminal_id\":\"scripted-pane\"}'::jsonb,
                    'native:observe-host:scripted-pane', 'observe-host',
                    '{\"pgid\":1234,\"start_time\":1700000000}'::jsonb)
                 ON CONFLICT (id) DO NOTHING",
                    &[&TRACKED, &source.machine_id, &source.project_id, &source.id],
                )
                .await
                .map_err(|_| unavailable())?;
            drop(client);
            self.pool
                .read_snapshot(async |tx| gobby_terminals::repository::get(tx, TRACKED).await)
                .await
                .map_err(|_| unavailable())
        })
    }

    fn deliver<'a>(
        &'a self,
        _caller: &'a Caller,
        target: &'a SessionRow,
        message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>> {
        Box::pin(async move {
            self.deliveries.fetch_add(1, Ordering::SeqCst);
            let origin = Uuid::parse_str(message.attached_origin.ok_or_else(unavailable)?)
                .map_err(|_| unavailable())?;
            let id = Uuid::new_v4();
            self.pool
                .get()
                .await
                .map_err(|_| unavailable())?
                .execute(
                    "INSERT INTO inter_session_messages
                        (id, from_session, to_session, content, priority, sent_at, message_type)
                     VALUES ($1, $2, $3, $4, 'normal', now(), 'message')",
                    &[&id, &origin, &target.id, &message.content],
                )
                .await
                .map_err(|_| unavailable())?;
            Ok(CliReceipt {
                message_id: id.to_string(),
                delivery: CliDelivery::Queued,
            })
        })
    }
}

struct Fixture {
    pool: Arc<Pool>,
    home: tempfile::TempDir,
    broker: BroadcastBroker,
    terminal: Arc<ScriptedTerminal>,
    observe: NativeObserve,
}

fn run(test: impl AsyncFnOnce(Fixture) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let home = tempfile::tempdir()?;
    std::fs::create_dir(home.path().join(".gobby"))?;
    std::fs::write(
        home.path().join(".gobby/project.json"),
        json!({"id": PROJECT.to_string(), "name": "observe-fixture"}).to_string(),
    )?;
    std::fs::create_dir(home.path().join("nested"))?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            acquire_timeout: Duration::from_secs(5),
            application_name: "gobby-gdaemon-observe-test".into(),
        },
    )?);
    let broker = BroadcastBroker::default();
    let terminal = Arc::new(ScriptedTerminal {
        pool: pool.clone(),
        releases: AtomicUsize::new(0),
        release: std::sync::Mutex::default(),
        deliveries: AtomicUsize::new(0),
    });
    let observe = NativeObserve::new(
        pool.clone(),
        LOCAL,
        Arc::new(|| Arc::from(POLICY)),
        home.path().to_owned(),
        terminal.clone(),
        broker.clone(),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let client = pool.get().await?;
        client.execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&DEPLOYMENT],
        ).await?;
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'observe@example.invalid', 'Fixture', 'unused')",
                &[&USER],
            )
            .await?;
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
                &[&LOCAL, &REMOTE, &USER],
            )
            .await?;
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'here'), ($2, 'away')",
                &[&PROJECT, &FOREIGN],
            )
            .await?;
        for (id, project, external, kind, seq) in [
            (SOURCE, PROJECT, "source-external", "terminal", 101_i32),
            (EXISTING, PROJECT, "existing-external", "web_chat", 102),
            (OTHER, FOREIGN, "other-external", "web_chat", 101),
            (
                FOREIGN_TERMINAL,
                FOREIGN,
                "foreign-terminal",
                "terminal",
                102,
            ),
        ] {
            client
                .execute(
                    "INSERT INTO sessions (id, external_id, project_id, machine_id, source,
                     session_type, status, seq_num, terminal_context, sandbox_policy_hash,
                     summary_markdown, handoff_markdown)
                 VALUES ($1, $2, $3, $4, 'codex', $5, 'active', $6,
                     '{\"parent_pid\":1234}'::jsonb, $7, 'private summary', 'private handoff')",
                    &[&id, &external, &project, &LOCAL, &kind, &seq, &POLICY],
                )
                .await?;
        }
        drop(client);
        pool.rebind_fence(gobby_core::write_fence::WriteFence::new(DEPLOYMENT, 1));
        test(Fixture {
            pool,
            home,
            broker,
            terminal,
            observe,
        })
        .await
    })
}

fn confined() -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: USER.to_string(),
        project_id: PROJECT.to_string(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    })
}

fn result<T>(value: std::result::Result<T, ObserveError>) -> Result<T> {
    value.map_err(|error| anyhow!("{}: {}", error.code, error.message))
}

fn listen(broker: &BroadcastBroker, id: WsConnectionId) -> Result<UnboundedReceiver<Message>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let sink = futures_util::sink::unfold(tx, |tx, message| async move {
        let _ = tx.send(message);
        Ok::<_, Infallible>(tx)
    });
    broker
        .register(
            ConnectionId::new(id.get()),
            EntryMode::Browser,
            true,
            sink,
            || {},
        )
        .map_err(|_| anyhow!("duplicate fixture connection"))?;
    Ok(rx)
}

async fn receives(rx: &mut UnboundedReceiver<Message>) -> Result<()> {
    anyhow::ensure!(
        matches!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv()).await?,
            Some(Message::Text(_))
        ),
        "expected one scoped broadcast"
    );
    Ok(())
}

#[test]
fn serial_db_observe_scopes_and_replaces_one_connections_subscriptions() -> Result<()> {
    run(async |f| {
        let caller = confined();
        let source = SOURCE.to_string();
        let selected = result(f.observe.session(&caller, &source).await)?;
        assert!(
            selected.is_some(),
            "seeded same-project terminal must be visible"
        );
        let selected = selected.context("seeded terminal")?;
        assert_eq!(selected.session_type, ObservedSessionType::Terminal);
        assert!(selected.locally_owned);
        assert_eq!(selected.external_id.as_deref(), Some("source-external"));
        assert!(
            result(
                f.observe
                    .session(&caller, &FOREIGN_TERMINAL.to_string())
                    .await
            )?
            .is_none()
        );

        let one = WsConnectionId::new(1);
        let two = WsConnectionId::new(2);
        let mut first = listen(&f.broker, one)?;
        let mut second = listen(&f.broker, two)?;
        f.broker.add_subscriptions(
            ConnectionId::new(one.get()),
            vec![format!("session_message:session_id={EXISTING}")],
        );
        let bind = ObservationBinding {
            session_id: source.clone(),
            project_id: PROJECT.to_string(),
            external_id: selected.external_id,
        };
        result(f.observe.bind(&caller, one, None, Some(&bind)).await)?;
        result(f.observe.bind(&caller, two, None, Some(&bind)).await)?;
        let frames = Batch::new(vec!["{}".into()]).map_err(|_| anyhow!("fixture batch"))?;
        let message = json!({"type":"session_message", "session_id":source});
        let hook = json!({"type":"hook_event", "session_id":"source-external"});
        for filter in [&message, &hook] {
            f.broker.publish(filter, &frames);
            receives(&mut first).await?;
            receives(&mut second).await?;
        }
        result(f.observe.bind(&caller, one, Some(&bind), None).await)?;
        result(f.observe.bind(&caller, one, None, Some(&bind)).await)?;
        f.observe.unbind_connection(one);
        f.observe.unbind_connection(one);
        for filter in [&message, &hook] {
            f.broker.publish(filter, &frames);
            receives(&mut second).await?;
        }
        // One unrelated selector proves the first connection still produces output.
        let other = json!({"type":"session_message", "session_id":EXISTING.to_string()});
        let marker =
            Batch::new(vec!["{\"marker\":true}".into()]).map_err(|_| anyhow!("fixture batch"))?;
        f.broker.publish(&other, &marker);
        let next = tokio::time::timeout(Duration::from_secs(2), first.recv()).await?;
        assert!(matches!(next, Some(Message::Text(text)) if text.as_str().contains("marker")));
        Ok(())
    })
}

#[test]
fn serial_db_cli_message_prepares_attachments_and_rechecks_scope_at_delivery() -> Result<()> {
    run(async |f| {
        let caller = confined();
        let target = SOURCE.to_string();
        let origin = EXISTING.to_string();
        let attachment = json!({"name":"note.txt","base64":"aGVsbG8="});
        let prompt = f
            .observe
            .prepare_cli_attachments(
                &caller,
                &target,
                "inspect",
                std::slice::from_ref(&attachment),
            )
            .await;
        assert!(
            prompt
                .as_ref()
                .is_ok_and(|value| value.contains("note.txt")),
            "expected a prepared attachment in the prompt"
        );
        let prompt = result(prompt)?;
        let receipt = result(
            f.observe
                .send_cli(
                    &caller,
                    CliMessage {
                        session_id: &target,
                        attached_origin: Some(&origin),
                        content: &prompt,
                        client_message_id: Some("fixture-message"),
                    },
                )
                .await,
        )?;
        assert_eq!(receipt.delivery, CliDelivery::Queued);
        let client = f.pool.get().await?;
        let rows = client.query("SELECT from_session, to_session, content FROM inter_session_messages WHERE id = $1",
            &[&Uuid::parse_str(&receipt.message_id)?]).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<_, Uuid>(0), EXISTING);
        assert_eq!(rows[0].get::<_, Uuid>(1), SOURCE);
        assert_eq!(rows[0].get::<_, String>(2), prompt);

        client
            .execute(
                "UPDATE sessions SET project_id = $1, seq_num = 9 WHERE id = $2",
                &[&FOREIGN, &SOURCE],
            )
            .await?;
        drop(client);
        assert!(
            f.observe
                .send_cli(
                    &caller,
                    CliMessage {
                        session_id: &target,
                        attached_origin: Some(&origin),
                        content: "refused",
                        client_message_id: None,
                    }
                )
                .await
                .is_err()
        );
        let refused = FOREIGN_TERMINAL.to_string();
        assert!(
            f.observe
                .prepare_cli_attachments(&caller, &refused, "refused", &[attachment])
                .await
                .is_err()
        );
        assert!(
            !f.home
                .path()
                .join("attachments/attached-sessions")
                .join(&refused)
                .exists()
        );
        assert!(
            f.observe
                .prepare_cli_attachments(
                    &Caller::BreakGlass,
                    &target,
                    "invalid",
                    &[json!({"name":"invalid","base64":"***"})]
                )
                .await
                .is_err()
        );
        assert_eq!(f.terminal.deliveries.load(Ordering::SeqCst), 1);
        Ok(())
    })
}

fn continuation<'a>(
    source: &'a str,
    project: &'a str,
    conversation: &'a str,
    existing: Option<&'a str>,
) -> ContinueRequest<'a> {
    ContinueRequest {
        source_session_id: source,
        project_id: project,
        conversation_id: conversation,
        existing_session_id: existing,
        provider: Some("codex"),
        model: Some("fixture-model"),
        reasoning_effort: None,
        chat_mode: Some("plan"),
        fallback_context: FallbackContext::Auto,
    }
}

#[test]
fn serial_db_continue_releases_local_terminal_before_converting_its_identity() -> Result<()> {
    run(async |f| {
        let caller = confined();
        let source = SOURCE.to_string();
        let project = PROJECT.to_string();
        let request = continuation(&source, &project, &source, Some(&source));

        *f.terminal.release.lock().expect("release script") = Release::Unconfirmed;
        let refused = f.observe.release_source(&caller, &source).await;
        assert!(refused.is_err());
        let client = f.pool.get().await?;
        let read =
            "SELECT session_type, machine_id, terminal_context, sandbox_enabled, sandbox_policy_hash, external_id
             FROM sessions WHERE id = $1";
        let row = client.query_one(read, &[&SOURCE]).await?;
        assert_eq!(row.get::<_, String>(0), "terminal");
        assert_eq!(row.get::<_, Value>(2), json!({"parent_pid":1234}));
        drop(client);

        *f.terminal.release.lock().expect("release script") = Release::Confirmed;
        let outcome = async {
            if let Some(reason) = result(f.observe.resume_blocked(&caller, &source).await)? {
                return Err(anyhow!("resume blocked: {reason}"));
            }
            result(f.observe.release_source(&caller, &source).await)?;
            result(f.observe.continue_session(&caller, request).await)
        }
        .await;
        assert_eq!(
            outcome.as_ref().ok().map(|row| row.session_id.as_str()),
            Some(source.as_str()),
            "expected resume to preserve the terminal's durable ID"
        );
        let continued = outcome?;
        assert!(continued.resumed);
        assert!(continued.injected_context.is_none());
        let client = f.pool.get().await?;
        let row = client.query_one(read, &[&SOURCE]).await?;
        assert_eq!(row.get::<_, String>(0), "web_chat");
        assert_eq!(row.get::<_, Uuid>(1), LOCAL);
        assert_eq!(row.get::<_, Value>(2), json!({}));
        assert_eq!(row.get::<_, Option<bool>>(3), Some(false));
        assert_eq!(row.get::<_, Option<String>>(4).as_deref(), Some(POLICY));
        assert_eq!(row.get::<_, String>(5), "source-external");
        assert_eq!(f.terminal.releases.load(Ordering::SeqCst), 2);
        assert!(
            f.observe
                .release_source(&caller, &FOREIGN_TERMINAL.to_string())
                .await
                .is_err()
        );
        assert_eq!(f.terminal.releases.load(Ordering::SeqCst), 2);

        client.execute("UPDATE sessions SET session_type = 'terminal', terminal_context = '{\"parent_pid\":1234}' WHERE id = $1",
            &[&SOURCE]).await?;
        let blocker = Uuid::new_v4();
        client.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
             VALUES ($1, $2, $3, 'codex', 'fixture agent', 'pending')",
            &[&blocker, &LOCAL, &SOURCE],
        ).await?;
        assert_eq!(
            result(f.observe.resume_blocked(&caller, &source).await)?.as_deref(),
            Some("session has a pending or running agent"),
        );
        assert!(f.observe.release_source(&caller, &source).await.is_err());
        assert_eq!(f.terminal.releases.load(Ordering::SeqCst), 2);
        client
            .execute("DELETE FROM agent_runs WHERE id = $1", &[&blocker])
            .await?;
        drop(client);
        *f.terminal.release.lock().expect("release script") = Release::OwnerChanged;
        let _ = f.observe.release_source(&caller, &source).await;
        assert!(f.observe.continue_session(&caller, request).await.is_err());
        let client = f.pool.get().await?;
        let row = client.query_one(read, &[&SOURCE]).await?;
        assert_eq!(row.get::<_, String>(0), "terminal");
        assert_eq!(row.get::<_, Uuid>(1), REMOTE);
        assert_eq!(row.get::<_, Value>(2), json!({"parent_pid":1234}));
        Ok(())
    })
}

async fn native_release_fixture(f: &Fixture) -> Result<(NativeObserve, Arc<ReleaseHost>, Value)> {
    let context = json!({"parent_pid": 1234, "gobby_terminal_id": TRACKED});
    let client = f.pool.get().await?;
    client
        .execute(
            "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
            &[&SOURCE, &context],
        )
        .await?;
    client
        .execute(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                    project_id, session_id, locator, locator_key, host_epoch, process)
                 VALUES ($1, 'native', 'gobby', 'live', 'observe-fixture', $2, $3, $4,
                    '{\"host_terminal_id\":\"observe-pane\"}'::jsonb,
                    'native:observe-host:observe-pane', 'observe-host',
                    '{\"pgid\":1234,\"start_time\":1700000000}'::jsonb)",
            &[&TRACKED, &LOCAL, &PROJECT, &SOURCE],
        )
        .await?;
    let host = Arc::new(ReleaseHost::default());
    let terminal = Arc::new(NativeObserveTerminal {
        pool: f.pool.clone(),
        terminals: SessionTerminals::with_host(f.pool.clone(), host.clone()),
    });
    let observe = NativeObserve::new(
        f.pool.clone(),
        LOCAL,
        Arc::new(|| Arc::from(POLICY)),
        f.home.path().to_owned(),
        terminal,
        f.broker.clone(),
    );
    Ok((observe, host, context))
}

#[test]
fn serial_db_continue_requires_the_lease_that_released_the_terminal() -> Result<()> {
    run(async |f| {
        let caller = confined();
        let source = SOURCE.to_string();
        let project = PROJECT.to_string();
        let (observe, host, context) = native_release_fixture(&f).await?;
        result(observe.release_source(&caller, &source).await)?;
        assert_eq!(host.kills.load(Ordering::SeqCst), 1);

        let client = f.pool.get().await?;
        let released = client
            .query_one(
                "SELECT t.state, s.terminal_context FROM terminals t
                 JOIN sessions s ON s.id = $2 WHERE t.id = $1",
                &[&TRACKED, &SOURCE],
            )
            .await?;
        assert_eq!(released.get::<_, String>(0), "exited");
        assert_eq!(released.get::<_, Value>(1), context);
        client
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                &[&DEPLOYMENT],
            )
            .await?;
        drop(client);
        f.pool
            .rebind_fence(gobby_core::write_fence::WriteFence::new(DEPLOYMENT, 2));

        let old_release = continuation(&source, &project, &source, Some(&source));
        assert!(
            observe
                .continue_session(&caller, old_release)
                .await
                .is_err(),
            "a release from the previous epoch cannot convert the terminal"
        );
        let client = f.pool.get().await?;
        let row = client
            .query_one(
                "SELECT session_type, terminal_context FROM sessions WHERE id = $1",
                &[&SOURCE],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), "terminal");
        assert_eq!(row.get::<_, Value>(1), context);
        drop(client);
        result(observe.release_source(&caller, &source).await)?;
        let retried = continuation(&source, &project, &source, Some(&source));
        let continued = result(observe.continue_session(&caller, retried).await)?;
        assert_eq!(continued.session_id, source);
        assert_eq!(
            host.kills.load(Ordering::SeqCst),
            1,
            "retry must not send a second kill"
        );
        Ok(())
    })
}

const TRACKED: Uuid = Uuid::from_u128(0x7418000000004000800000000000000a);
const REPLACEMENT: Uuid = Uuid::from_u128(0x7418000000004000800000000000000b);

#[test]
fn serial_db_continue_refuses_an_older_exit_after_an_untracked_resume() -> Result<()> {
    run(async |f| {
        let caller = confined();
        let source = SOURCE.to_string();
        let project = PROJECT.to_string();
        let (observe, host, _) = native_release_fixture(&f).await?;
        result(observe.release_source(&caller, &source).await)?;
        let kills_before_resume = host.kills.load(Ordering::SeqCst);
        assert_eq!(kills_before_resume, 1);

        let untracked = json!({"parent_pid": 5678});
        let client = f.pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
                &[&SOURCE, &untracked],
            )
            .await?;
        drop(client);

        assert!(observe.release_source(&caller, &source).await.is_err());
        let request = continuation(&source, &project, &source, Some(&source));
        assert!(observe.continue_session(&caller, request).await.is_err());
        assert_eq!(host.kills.load(Ordering::SeqCst), kills_before_resume);
        let client = f.pool.get().await?;
        let row = client
            .query_one(
                "SELECT s.session_type, s.terminal_context, t.state FROM sessions s
                 JOIN terminals t ON t.session_id = s.id WHERE s.id = $1 AND t.id = $2",
                &[&SOURCE, &TRACKED],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), "terminal");
        assert_eq!(row.get::<_, Value>(1), untracked);
        assert_eq!(row.get::<_, String>(2), "exited");
        Ok(())
    })
}

#[test]
fn serial_db_binding_and_in_place_conversion_exclude_each_other() -> Result<()> {
    run(async |f| {
        let mut client = f.pool.get().await?;
        client
            .execute(
                "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                    project_id, locator, locator_key, host_epoch, process)
                 VALUES ($1, 'native', 'gobby', 'live', 'observe-replacement', $2, $3,
                    '{\"host_terminal_id\":\"replacement-pane\"}'::jsonb,
                    'native:observe-host:replacement-pane', 'observe-host',
                    '{\"pgid\":2345,\"start_time\":1700000000}'::jsonb)",
                &[&REPLACEMENT, &LOCAL, &PROJECT],
            )
            .await?;
        let conversion = client.transaction().await?;
        conversion
            .query_one(
                "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
                &[&SOURCE],
            )
            .await?;
        let bind = bind_replacement(&f.pool);
        tokio::pin!(bind);
        let wait_on_conversion = async {
            loop {
                let row = conversion
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE NOT granted
                           AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                        &[],
                    )
                    .await?;
                if row.get::<_, bool>(0) {
                    return Ok::<_, tokio_postgres::Error>(());
                }
            }
        };
        let early = tokio::select! {
            outcome = &mut bind => Some(outcome?),
            blocked = tokio::time::timeout(Duration::from_secs(5), wait_on_conversion) => {
                blocked.context("bind did not reach the source session lock")??;
                None
            }
        };
        conversion
            .execute(
                "UPDATE sessions SET session_type = 'web_chat' WHERE id = $1",
                &[&SOURCE],
            )
            .await?;
        conversion.commit().await?;
        let pending_bind = match early {
            Some(outcome) => outcome,
            None => bind.await?,
        };
        let holder = client
            .query_one(
                "SELECT session_id FROM terminals WHERE id = $1",
                &[&REPLACEMENT],
            )
            .await?
            .get::<_, Option<Uuid>>(0);

        client
            .execute(
                "UPDATE terminals SET session_id = NULL, last_bound_session_id = NULL WHERE id = $1",
                &[&REPLACEMENT],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET session_type = 'terminal' WHERE id = $1",
                &[&SOURCE],
            )
            .await?;
        drop(client);
        let caller = confined();
        let source = SOURCE.to_string();
        let project = PROJECT.to_string();
        result(f.observe.release_source(&caller, &source).await)?;
        assert!(matches!(
            bind_replacement(&f.pool).await?,
            BindOutcome::Bound { .. }
        ));
        let request = continuation(&source, &project, &source, Some(&source));
        let refused_conversion = f.observe.continue_session(&caller, request).await.is_err();
        let kind = f
            .pool
            .get()
            .await?
            .query_one(
                "SELECT session_type FROM sessions WHERE id = $1",
                &[&SOURCE],
            )
            .await?
            .get::<_, String>(0);

        assert_eq!(
            (
                early.is_none(),
                pending_bind,
                holder,
                refused_conversion,
                kind.as_str()
            ),
            (true, BindOutcome::Refused, None, true, "terminal"),
            "conversion excludes later binds, and an earlier committed bind refuses conversion"
        );
        Ok(())
    })
}

async fn bind_replacement(pool: &Pool) -> Result<BindOutcome, RepositoryError> {
    pool.fenced_transaction(None, async |tx| {
        session_binding::bind_session(tx, REPLACEMENT, SOURCE, PROJECT, None).await
    })
    .await
}

#[derive(Clone, Default)]
struct ReleaseHost {
    kills: Arc<AtomicUsize>,
}

impl ExpiryHost for ReleaseHost {
    fn machine(&self) -> Uuid {
        LOCAL
    }

    fn open(&self) -> BoxFut<'_, Result<Box<dyn ExpiryControl>, ControlError>> {
        Box::pin(async { Ok(Box::new(self.clone()) as Box<dyn ExpiryControl>) })
    }
}

impl ExpiryControl for ReleaseHost {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(async {
            let kills = self.kills.load(Ordering::SeqCst);
            let terminals = if kills == 0 {
                vec![json!({
                    "host_terminal_id": "observe-pane",
                    "terminal_id": TRACKED.to_string(),
                    "pgid": 1234,
                    "start_time": 1700000000,
                    "commit_state": "committed",
                })]
            } else {
                Vec::new()
            };
            Ok(Inventory {
                epoch: "observe-host".into(),
                seq: kills as u64,
                terminals,
            })
        })
    }

    fn kill_reporting<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        _grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        Box::pin(async move {
            assert_eq!(host_terminal_id, "observe-pane");
            self.kills.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
    }
}

#[test]
fn serial_db_continue_keeps_eligible_destination_or_creates_one_linked_child() -> Result<()> {
    run(async |f| {
        let caller = confined();
        let source = SOURCE.to_string();
        let project = PROJECT.to_string();
        let existing = EXISTING.to_string();
        let client = f.pool.get().await?;
        client
            .execute(
                "UPDATE sessions SET session_type = 'web_chat' WHERE id = $1",
                &[&SOURCE],
            )
            .await?;
        drop(client);
        let keep = f
            .observe
            .continue_session(
                &caller,
                continuation(&source, &project, &existing, Some(&existing)),
            )
            .await;
        assert_eq!(
            keep.as_ref().ok().map(|row| row.session_id.as_str()),
            Some(existing.as_str()),
            "expected an eligible web destination to keep its ID"
        );
        let kept = result(keep)?;
        assert!(!kept.resumed);
        assert_eq!(kept.injected_context.as_deref(), Some("private summary"));
        let new_conversation = Uuid::new_v4().to_string();
        let child = result(
            f.observe
                .continue_session(
                    &caller,
                    continuation(&source, &project, &new_conversation, None),
                )
                .await,
        )?;
        assert_eq!(child.session_id, new_conversation);
        assert!(!child.resumed);
        assert_eq!(child.injected_context.as_deref(), Some("private summary"));
        let child = Uuid::parse_str(&child.session_id)?;
        assert_ne!(child, SOURCE);
        assert_ne!(child, EXISTING);
        let client = f.pool.get().await?;
        let saved = client.query_one(
            "SELECT parent_session_id, project_id, machine_id, session_type, sandbox_policy_hash
             FROM sessions WHERE id = $1", &[&child],
        ).await?;
        assert_eq!(saved.get::<_, Option<Uuid>>(0), Some(SOURCE));
        assert_eq!(saved.get::<_, Uuid>(1), PROJECT);
        assert_eq!(saved.get::<_, Uuid>(2), LOCAL);
        assert_eq!(saved.get::<_, String>(3), "web_chat");
        assert_eq!(saved.get::<_, Option<String>>(4).as_deref(), Some(POLICY));
        for id in [EXISTING, child] {
            let saved = client
                .query_one("SELECT external_id FROM sessions WHERE id = $1", &[&id])
                .await?;
            assert!(saved.get::<_, String>(0).starts_with("web-chat-bootstrap:"));
        }
        let foreign = OTHER.to_string();
        let before = client
            .query_one("SELECT count(*) FROM sessions", &[])
            .await?
            .get::<_, i64>(0);
        assert!(
            f.observe
                .continue_session(
                    &caller,
                    continuation(&source, &project, &foreign, Some(&foreign)),
                )
                .await
                .is_err()
        );
        assert_eq!(
            client
                .query_one("SELECT count(*) FROM sessions", &[])
                .await?
                .get::<_, i64>(0),
            before
        );
        Ok(())
    })
}

fn post(body: Value) -> Result<Request<Body>> {
    let mut request = Request::post("/api/sessions/web-chat")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))?;
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BreakGlass));
    Ok(request)
}

#[test]
fn serial_db_session_creation_uses_daemon_values_and_persists_the_result() -> Result<()> {
    run(async |f| {
        let host = NativeSessionCreate::new(f.pool.clone(), LOCAL, Arc::new(|| Arc::from(POLICY)));
        let body = json!({
            "provider":"codex", "model":"endpoint:workstation/example", "chat_mode":"normal",
            "cwd": f.home.path().join("nested"), "machine_id": REMOTE.to_string(),
            "is_local":false, "sandbox_enabled":true, "sandbox_policy_hash":"forged"
        });
        let response = SessionCreateRoute::new(Some(host))
            .serve(post(body.clone())?)
            .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "expected a durable session"
        );
        let envelope: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
        assert_eq!(envelope["status"], "created");
        let id = Uuid::parse_str(
            envelope["session"]["id"]
                .as_str()
                .context("session result ID")?,
        )?;
        let client = f.pool.get().await?;
        let row = client
            .query_one(
                "SELECT project_id, machine_id, session_type, source, model, is_local,
                 sandbox_enabled, sandbox_policy_hash, chat_mode
             FROM sessions WHERE id = $1",
                &[&id],
            )
            .await?;
        assert_eq!(row.get::<_, Uuid>(0), PROJECT);
        assert_eq!(row.get::<_, Uuid>(1), LOCAL);
        assert_eq!(row.get::<_, String>(2), "web_chat");
        assert_eq!(row.get::<_, String>(3), "codex");
        assert_eq!(
            row.get::<_, Option<String>>(4).as_deref(),
            Some("endpoint:workstation/example")
        );
        assert!(row.get::<_, bool>(5));
        assert_eq!(row.get::<_, Option<bool>>(6), Some(false));
        assert_eq!(row.get::<_, Option<String>>(7).as_deref(), Some(POLICY));
        assert_eq!(row.get::<_, Option<String>>(8).as_deref(), Some("normal"));

        let before = client
            .query_one("SELECT count(*) FROM sessions", &[])
            .await?
            .get::<_, i64>(0);
        let unknown = NativeSessionCreate::new(
            f.pool.clone(),
            Uuid::new_v4(),
            Arc::new(|| Arc::from(POLICY)),
        );
        let response = SessionCreateRoute::new(Some(unknown))
            .serve(post(body)?)
            .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            client
                .query_one("SELECT count(*) FROM sessions", &[])
                .await?
                .get::<_, i64>(0),
            before
        );
        Ok(())
    })
}
