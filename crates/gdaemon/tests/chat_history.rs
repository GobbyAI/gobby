//! Chat history through the daemon front door and the fixture-only native family.

#[path = "chat_history/replay.rs"]
mod replay;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use gobby_chat::{CHAT, ConfinedHistory};
use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::admission::{Admission, AgentClaims, Caller, Confinement};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::grant::{DirectConnections, managed_direct_grant};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::admission::browser::BROWSER_COOKIE_PREFIX;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::compare::{CompareLog, log_path};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_projects::attachments::namespace::AttachmentNamespace;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_postgres::{Client, NoTls};
use tower_service::Service;

use super::common::TIMEOUT;
use super::fixture_database::ready_database;

const FULL: &str = include_str!("../../../tests/contracts/v3/chat_history_get_full.json");
const PAGE: &str = include_str!("../../../tests/contracts/v3/chat_history_get_page.json");
const INVALID: &str =
    include_str!("../../../tests/contracts/v3/chat_history_get_out_of_range.json");
const DELETE: &str = include_str!("../../../tests/contracts/v3/chat_history_delete_local.json");
const FULL_SQL: &str = include_str!("../../../tests/contracts/v3/seeds/chat_history_get_full.sql");
const PAGE_SQL: &str = include_str!("../../../tests/contracts/v3/seeds/chat_history_get_page.sql");
const DELETE_SQL: &str =
    include_str!("../../../tests/contracts/v3/seeds/chat_history_delete_local.sql");
const FULL_PATH: &str = "/api/chat/corpus-chat-read/messages";
const DELETE_PATH: &str = "/api/chat/corpus-chat-delete/messages";
const DELETE_KEY: &str = "corpus-chat-delete";
const BACKEND_BODY: &str = "python history fixture";

struct TestKey;

impl KeyResolver for TestKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: "chat-fixture-user".into(),
                machine_id: "chat-fixture-machine".into(),
                key_id: "chat-fixture-key".into(),
            }))
        })
    }
}

struct Python {
    addr: SocketAddr,
    calls: Arc<AtomicUsize>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Python {
    async fn start(delete_pool: Option<Arc<Pool>>) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let router = Router::new().fallback(move |method: Method, uri: axum::http::Uri| {
            let seen = Arc::clone(&seen);
            let delete_pool = delete_pool.clone();
            async move {
                let json_reply = |status, body: Value| {
                    (
                        status,
                        [(header::CONTENT_TYPE, "application/json")],
                        body.to_string(),
                    )
                };
                seen.fetch_add(1, Ordering::SeqCst);
                if let Some(pool) = delete_pool {
                    if method != Method::DELETE || uri.path() != DELETE_PATH {
                        return json_reply(StatusCode::METHOD_NOT_ALLOWED, Value::Null);
                    }
                    let result = async {
                        pool.get()
                            .await?
                            .execute(
                                "DELETE FROM chat_messages WHERE conversation_id = $1",
                                &[&DELETE_KEY],
                            )
                            .await
                            .map_err(anyhow::Error::from)
                    }
                    .await;
                    return match result {
                        Ok(deleted) => json_reply(StatusCode::OK, json!({"deleted": deleted})),
                        Err(error) => {
                            json_reply(StatusCode::INTERNAL_SERVER_ERROR, json!(error.to_string()))
                        }
                    };
                }
                json_reply(StatusCode::OK, json!(BACKEND_BODY))
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(Self { addr, calls, task })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Drop for Python {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Fixture {
    client: Client,
    pool: Arc<Pool>,
    _database: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Option<Self>> {
        let Some(database) = tokio::task::spawn_blocking(ready_database).await? else {
            return Ok(None);
        };
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(connection);
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-chat-history-test".into(),
                acquire_timeout: TIMEOUT,
            },
        )?);
        Ok(Some(Self {
            client,
            pool,
            _database: database,
        }))
    }

    async fn count(&self, conversation: &str) -> Result<i64> {
        let row = self
            .client
            .query_one(
                "SELECT count(*) FROM chat_messages WHERE conversation_id = $1",
                &[&conversation],
            )
            .await?;
        Ok(row.try_get(0)?)
    }
}

struct Harness {
    state: FrontDoorState,
    python: Python,
    home: TempDir,
}

impl Harness {
    async fn open(
        pool: Option<Arc<Pool>>,
        namespace: AttachmentNamespace,
        confined: ConfinedHistory,
        compare_delete_pool: Option<Arc<Pool>>,
    ) -> Result<Self> {
        Self::open_with_bootstrap(
            pool,
            namespace,
            confined,
            compare_delete_pool,
            "datastore_mode: local\n",
        )
        .await
    }

    async fn open_with_bootstrap(
        pool: Option<Arc<Pool>>,
        namespace: AttachmentNamespace,
        confined: ConfinedHistory,
        compare_delete_pool: Option<Arc<Pool>>,
        bootstrap: &str,
    ) -> Result<Self> {
        Self::open_with_owner(
            pool,
            namespace,
            confined,
            compare_delete_pool,
            bootstrap,
            None,
        )
        .await
    }

    async fn open_with_owner(
        pool: Option<Arc<Pool>>,
        namespace: AttachmentNamespace,
        confined: ConfinedHistory,
        compare_delete_pool: Option<Arc<Pool>>,
        bootstrap: &str,
        owner: Option<Arc<dyn gobby_projects::files_owner::FilesOwner>>,
    ) -> Result<Self> {
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("bootstrap.yaml"), bootstrap)?;
        let python = Python::start(compare_delete_pool).await?;
        let auth = Arc::new(AuthState::new(
            "chat-fixture-backend".into(),
            Some(Arc::new(TestKey)),
            Default::default(),
        )?);
        let mut state = FrontDoorState::new(python.addr, BackendState::Down, auth);
        let mut extensions = Extensions::new();
        extensions.insert(namespace);
        extensions.insert(confined);
        if let Some(owner) = owner {
            extensions.insert(owner);
        }
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        state.context = Arc::new(FamilyContext::new(ContextParts {
            publisher: state.context.publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: pool,
            config,
            home: home.path().to_path_buf(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        }));
        state.compare_log = Some(Arc::new(CompareLog::open(home.path())?));
        let family: &dyn RouteFamily<FrontDoorState> = &CHAT;
        family
            .start(&state.context)
            .await
            .map_err(|error| anyhow!("start chat fixture: {error:?}"))?;
        Ok(Self {
            state,
            python,
            home,
        })
    }

    async fn native(pool: Option<Arc<Pool>>, namespace: AttachmentNamespace) -> Result<Self> {
        Self::open(pool, namespace, ConfinedHistory::PythonOwned, None).await
    }

    async fn call(
        &self,
        families: &[&'static dyn RouteFamily<FrontDoorState>],
        backend: Option<RouteBackend>,
        request: Request<Body>,
    ) -> Result<(StatusCode, Value)> {
        let routes = backend.map_or_else(BTreeMap::new, |backend| {
            BTreeMap::from([("chat".into(), backend)])
        });
        let table = RouteTable::new(families, &routes, &self.state);
        let door = FrontDoor::new(self.state.clone(), table);
        let peer = SocketAddr::from(([127, 0, 0, 1], 49153));
        reply(timeout(TIMEOUT, door.handle(request, peer, false)).await?).await
    }

    async fn operator(&self, method: Method, target: &str) -> Result<(StatusCode, Value)> {
        let response = self
            .call(
                &[&CHAT],
                Some(RouteBackend::Native),
                request(method, target)?,
            )
            .await?;
        assert_eq!(
            self.python.calls(),
            0,
            "fixture response must come from Rust for {target}"
        );
        Ok(response)
    }
}

fn request(method: Method, target: &str) -> Result<Request<Body>> {
    Ok(Request::builder()
        .method(method)
        .uri(target)
        .header(header::HOST, "localhost")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", gobby_core::api_key_format::encode(&[7; 32])),
        )
        .body(Body::empty())?)
}

fn confined_request(method: Method, target: &str) -> Result<Request<Body>> {
    let mut request = Request::builder()
        .method(method)
        .uri(target)
        .header(header::HOST, "localhost")
        .header(
            header::COOKIE,
            format!("gobby_session={BROWSER_COOKIE_PREFIX}chat-confined-fixture"),
        )
        .body(Body::empty())?;
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BrowserConfined(Confinement {
            user_id: "chat-confined-user".into(),
            project_id: "chat-confined-project".into(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        })));
    Ok(request)
}

async fn reply(response: Response<Body>) -> Result<(StatusCode, Value)> {
    let (parts, body) = response.into_parts();
    assert_eq!(
        parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
    );
    let bytes = to_bytes(body, 128 * 1024).await?;
    Ok((parts.status, serde_json::from_slice(&bytes)?))
}

fn corpus(record: &str) -> Result<(Method, String, StatusCode, Value)> {
    let record: Value = serde_json::from_str(record)?;
    let request = &record["request"];
    let response = &record["response"];
    let method = request["method"].as_str().expect("corpus method").parse()?;
    let mut target = request["path"].as_str().expect("corpus path").to_owned();
    let query = request["query"].as_object().expect("corpus query object");
    if !query.is_empty() {
        let serialized = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(
                query
                    .iter()
                    .map(|(name, value)| (name, value.as_str().expect("corpus query string"))),
            )
            .finish();
        target.push('?');
        target.push_str(&serialized);
    }
    let status = StatusCode::from_u16(u16::try_from(
        response["status"].as_u64().expect("corpus status"),
    )?)?;
    Ok((method, target, status, response["body"].clone()))
}

#[tokio::test]
async fn history_get_native_replays_corpus() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(FULL_SQL).await?;
    db.client.batch_execute(PAGE_SQL).await?;
    let harness = Harness::native(Some(Arc::clone(&db.pool)), AttachmentNamespace::Legacy).await?;
    for record in [FULL, PAGE, INVALID] {
        let (method, target, status, body) = corpus(record)?;
        assert_eq!(
            harness.operator(method, &target).await?,
            (status, body),
            "{target}"
        );
    }
    Ok(())
}

async fn check_confined_refusal(method: Method) -> Result<()> {
    let Some(mut db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(DELETE_SQL).await?;
    let harness = Harness::open(
        Some(Arc::clone(&db.pool)),
        AttachmentNamespace::Legacy,
        ConfinedHistory::NativeRefusal,
        None,
    )
    .await?;
    let lock = db.client.transaction().await?;
    lock.batch_execute("LOCK TABLE chat_messages, chat_attachments IN ACCESS EXCLUSIVE MODE")
        .await?;
    // The shared browser verifier supplies this caller in the live path. Inject
    // its typed result at the family seam to exercise only the approved S3 fixture.
    let (parts, body) = confined_request(method, DELETE_PATH)?.into_parts();
    let family: &dyn RouteFamily<FrontDoorState> = &CHAT;
    assert!(
        family.claims(&parts),
        "approved fixture must claim confined history"
    );
    let mut router = family.router().with_state(harness.state.clone());
    let response = timeout(TIMEOUT, router.call(Request::from_parts(parts, body))).await??;
    assert_eq!(
        reply(response).await?,
        (StatusCode::NOT_FOUND, json!({"detail": "Not Found"}))
    );
    assert_eq!(
        harness.python.calls(),
        0,
        "confined refusal must not reach the backend"
    );
    lock.rollback().await?;
    assert_eq!(db.count(DELETE_KEY).await?, 2);
    Ok(())
}

#[tokio::test]
async fn history_confined_get_refuses_without_read() -> Result<()> {
    check_confined_refusal(Method::GET).await
}

#[tokio::test]
async fn history_confined_delete_refuses_without_mutation() -> Result<()> {
    check_confined_refusal(Method::DELETE).await
}

#[tokio::test]
async fn history_operator_get_reads_the_same_seeded_conversation() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(FULL_SQL).await?;
    let harness = Harness::native(Some(Arc::clone(&db.pool)), AttachmentNamespace::Legacy).await?;
    let row_count = db.count("corpus-chat-read").await?;
    let (method, target, status, body) = corpus(FULL)?;
    assert_eq!(harness.operator(method, &target).await?, (status, body));
    assert_eq!(row_count, 3);
    assert_eq!(db.count("corpus-chat-read").await?, row_count);
    Ok(())
}

#[tokio::test]
async fn history_operator_delete_mutates_the_same_seeded_conversation() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(DELETE_SQL).await?;
    assert_eq!(db.count(DELETE_KEY).await?, 2);
    let harness = Harness::native(Some(Arc::clone(&db.pool)), AttachmentNamespace::Legacy).await?;
    let (method, target, status, body) = corpus(DELETE)?;
    assert_eq!(harness.operator(method, &target).await?, (status, body));
    assert_eq!(db.count(DELETE_KEY).await?, 0);
    assert_eq!(db.count("corpus-chat-kept").await?, 1);
    Ok(())
}

#[cfg(unix)]
mod local_attachment_delete {
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::DirBuilderExt;

    use super::*;

    const PROJECT: &str = "ea47971f-2322-4894-a876-25d6cd9af602";
    const ATTACHMENT_IDS: [&str; 2] = [CONVERSATION_ATTACHMENT, MESSAGE_ATTACHMENT];
    const BYTES: &[u8] = b"attachment fixture";

    async fn attachment_count(db: &Fixture) -> Result<i64> {
        let row = db
            .client
            .query_one(
                "SELECT count(*) FROM chat_attachments WHERE id IN ($1::text::uuid, $2::text::uuid)",
                &[&ATTACHMENT_IDS[0], &ATTACHMENT_IDS[1]],
            )
            .await?;
        Ok(row.get(0))
    }

    async fn check_delete(
        namespace: AttachmentNamespace,
        directory: &str,
        overlapping: bool,
    ) -> Result<()> {
        let Some(db) = Fixture::open().await? else {
            return Ok(());
        };
        db.client.batch_execute(DELETE_SQL).await?;
        db.client
            .batch_execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('ea47971f-2322-4894-a876-25d6cd9af601', 'chat@example.test', 'Chat', 'fixture');
                 INSERT INTO machines (id, owner_user_id)
                 VALUES ('ea47971f-2322-4894-a876-25d6cd9af601', 'ea47971f-2322-4894-a876-25d6cd9af601');
                 INSERT INTO projects (id, name)
                 VALUES ('ea47971f-2322-4894-a876-25d6cd9af602', 'Chat');",
            )
            .await?;
        let message: String = db
            .client
            .query_one(
                "SELECT id::text FROM chat_messages WHERE conversation_id = $1 AND seq = 1",
                &[&DELETE_KEY],
            )
            .await?
            .get(0);
        let files = tempfile::tempdir()?;
        let root = files.path().join("files");
        DirBuilder::new().mode(0o700).create(&root)?;
        let mut paths = Vec::new();
        let size_bytes = i32::try_from(BYTES.len())?;
        for (id, conversation, message_id) in [
            (ATTACHMENT_IDS[0], Some(DELETE_KEY), None),
            (ATTACHMENT_IDS[1], None, Some(message.as_str())),
        ] {
            let parent = format!("{directory}/{PROJECT}/{}/{id}", &id[..2]);
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(&parent))?;
            let locator = format!("{parent}/fixture.png");
            let path = root.join(&locator);
            fs::write(&path, BYTES)?;
            db.client
                .execute(
                    "INSERT INTO chat_attachments (id, machine_id, project_id, conversation_id,
                        message_id, filename, mime_type, size_bytes, local_path, bound_at, published)
                     VALUES ($1::text::uuid, 'ea47971f-2322-4894-a876-25d6cd9af601', $2::text::uuid,
                        $3, $4, 'fixture.png', 'image/png', $5, $6, now(), true)",
                    &[&id, &PROJECT, &conversation, &message_id, &size_bytes, &locator],
                )
                .await?;
            assert_eq!(fs::read(&path)?, BYTES);
            paths.push(path);
        }
        assert_eq!(db.count(DELETE_KEY).await?, 2);
        assert_eq!(attachment_count(&db).await?, 2);
        let bootstrap = format!("datastore_mode: local\nfiles_home: {}\n", json!(root));
        let harness = Harness::open_with_bootstrap(
            Some(Arc::clone(&db.pool)),
            namespace,
            ConfinedHistory::default(),
            None,
            &bootstrap,
        )
        .await?;
        if overlapping {
            check_overlapping_delete(&db, &harness).await?;
        } else {
            assert_eq!(
                harness.operator(Method::DELETE, DELETE_PATH).await?,
                (StatusCode::OK, json!({"deleted": 2}))
            );
        }
        assert_eq!(db.count(DELETE_KEY).await?, 0);
        assert_eq!(db.count("corpus-chat-kept").await?, 1);
        assert_eq!(attachment_count(&db).await?, 0, "attachment rows remain");
        for path in paths {
            assert!(
                !path.try_exists()?,
                "attachment remains at {}",
                path.display()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn history_delete_removes_rows_and_bytes_in_legacy_layout() -> Result<()> {
        check_delete(AttachmentNamespace::Legacy, "_personal/attachments", false).await
    }

    #[tokio::test]
    async fn history_delete_removes_rows_and_bytes_in_canonical_layout() -> Result<()> {
        check_delete(AttachmentNamespace::Canonical, "attachments", false).await
    }

    async fn check_overlapping_delete(db: &Fixture, harness: &Harness) -> Result<()> {
        // Pause the first request between owning the fence and reading the attachment table.
        db.client
            .batch_execute("BEGIN; LOCK TABLE chat_attachments IN ACCESS EXCLUSIVE MODE")
            .await?;
        let first = harness.operator(Method::DELETE, DELETE_PATH);
        tokio::pin!(first);
        let fence_active = async {
            loop {
                let row = db
                    .client
                    .query_opt(
                        "SELECT 1 FROM chat_attachment_cleanup_fences
                         WHERE scope_kind = 'conversation' AND scope_id = $1 AND state = 'active'",
                        &[&DELETE_KEY],
                    )
                    .await?;
                if row.is_some() {
                    return Ok::<(), tokio_postgres::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            result = timeout(TIMEOUT, fence_active) => result??,
            result = &mut first => anyhow::bail!("first DELETE completed before cleanup: {result:?}"),
        }

        let waiting = Arc::new(tokio::sync::Notify::new());
        let mut request = request(Method::DELETE, DELETE_PATH)?;
        request
            .extensions_mut()
            .insert(gobby_chat::HistoryDeleteWaitObserver(Arc::clone(&waiting)));
        let second = async {
            harness
                .call(&[&CHAT], Some(RouteBackend::Native), request)
                .await
        };
        tokio::pin!(second);
        tokio::select! {
            result = &mut second => anyhow::bail!("second DELETE returned before the first completed: {result:?}"),
            result = timeout(TIMEOUT, waiting.notified()) => {
                result.context("second DELETE did not wait for the first")?;
            }
        };
        assert_eq!(db.count(DELETE_KEY).await?, 2);
        db.client.batch_execute("COMMIT").await?;

        let (first, second) = tokio::join!(timeout(TIMEOUT, first), timeout(TIMEOUT, second));
        assert_eq!(first??, (StatusCode::OK, json!({"deleted": 2})));
        assert_eq!(second??, (StatusCode::OK, json!({"deleted": 0})));
        assert_eq!(harness.python.calls(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn overlapping_history_deletes_remove_message_linked_attachments_in_legacy_layout()
    -> Result<()> {
        check_delete(AttachmentNamespace::Legacy, "_personal/attachments", true).await
    }

    #[tokio::test]
    async fn overlapping_history_deletes_remove_message_linked_attachments_in_canonical_layout()
    -> Result<()> {
        check_delete(AttachmentNamespace::Canonical, "attachments", true).await
    }
}

#[tokio::test]
async fn history_remote_datastore_respects_proxy_delete_and_native_get() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(DELETE_SQL).await?;
    db.client.batch_execute(FULL_SQL).await?;
    let harness = Harness::open_with_bootstrap(
        Some(Arc::clone(&db.pool)),
        AttachmentNamespace::Legacy,
        ConfinedHistory::PythonOwned,
        None,
        "datastore_mode: remote\n",
    )
    .await?;
    assert_eq!(db.count(DELETE_KEY).await?, 2);
    assert_eq!(
        harness
            .call(&[&CHAT], None, request(Method::DELETE, DELETE_PATH)?)
            .await?,
        (StatusCode::OK, json!(BACKEND_BODY)),
    );
    assert_eq!(harness.python.calls(), 1);
    assert_eq!(db.count(DELETE_KEY).await?, 2);
    let (method, target, status, body) = corpus(FULL)?;
    assert_eq!(
        harness
            .call(
                &[&CHAT],
                Some(RouteBackend::Native),
                request(method, &target)?,
            )
            .await?,
        (status, body),
    );
    assert_eq!(harness.python.calls(), 1);
    Ok(())
}

mod remote_history_owner {
    use std::sync::Mutex;

    use axum::body::Bytes;
    use axum::http::{HeaderMap, Uri};
    use gobby_core::route_family::BoxFut;
    use gobby_projects::files_owner::{
        FilesOwner, HOP_HEADER, HistoryDeleteError, PreparedHistoryDelete,
    };

    use super::*;

    const REMOTE_WITH_OWNER: &str = "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:9\n";
    const AUTH_REFUSAL: &str = "Daemon authentication failed: API key missing or stale; run 'gobby auth login' to provision this machine's bootstrap key";

    struct OwnerDelete {
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    }

    struct OwnerProbe {
        requests: Mutex<Vec<OwnerDelete>>,
        status: StatusCode,
        body: &'static str,
    }

    impl OwnerProbe {
        fn new(status: StatusCode, body: &'static str) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                status,
                body,
            })
        }

        fn take_requests(&self) -> Vec<OwnerDelete> {
            std::mem::take(&mut *self.requests.lock().expect("owner probe request lock"))
        }
    }

    impl FilesOwner for OwnerProbe {
        fn forward(&self, _request: Request<Body>) -> BoxFut<'_, Response<Body>> {
            Box::pin(async {
                Response::builder()
                    .status(StatusCode::NOT_IMPLEMENTED)
                    .body(Body::empty())
                    .expect("static fixture response")
            })
        }

        fn forward_history_delete(
            &self,
            request: PreparedHistoryDelete,
        ) -> BoxFut<'_, Result<Response<Body>, HistoryDeleteError>> {
            Box::pin(async move {
                let (parts, body) = request.into_request().into_parts();
                let body = to_bytes(body, 4096)
                    .await
                    .map_err(|_| HistoryDeleteError::Transport)?;
                self.requests
                    .lock()
                    .expect("owner probe request lock")
                    .push(OwnerDelete {
                        method: parts.method,
                        uri: parts.uri,
                        headers: parts.headers,
                        body,
                    });
                Response::builder()
                    .status(self.status)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(self.body))
                    .map_err(|_| HistoryDeleteError::Transport)
            })
        }
    }

    async fn remote_fixture(db: &Fixture, owner: Option<Arc<dyn FilesOwner>>) -> Result<Harness> {
        db.client.batch_execute(DELETE_SQL).await?;
        let bootstrap = if owner.is_some() {
            REMOTE_WITH_OWNER
        } else {
            "datastore_mode: remote\n"
        };
        Harness::open_with_owner(
            Some(Arc::clone(&db.pool)),
            AttachmentNamespace::Legacy,
            ConfinedHistory::PythonOwned,
            None,
            bootstrap,
            owner,
        )
        .await
    }

    async fn delete(harness: &Harness, request: Request<Body>) -> Result<(StatusCode, Value)> {
        harness
            .call(&[&CHAT], Some(RouteBackend::Native), request)
            .await
    }

    #[tokio::test]
    async fn remote_get_reads_locally() -> Result<()> {
        let Some(db) = Fixture::open().await? else {
            return Ok(());
        };
        db.client.batch_execute(FULL_SQL).await?;
        let owner = OwnerProbe::new(StatusCode::OK, r#"{"deleted":3}"#);
        let harness = remote_fixture(&db, Some(owner.clone())).await?;
        let (method, target, status, body) = corpus(FULL)?;
        assert_eq!(harness.operator(method, &target).await?, (status, body));
        assert!(owner.take_requests().is_empty());
        assert_eq!(db.count(DELETE_KEY).await?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn remote_delete_forwards_once_without_local_write() -> Result<()> {
        let Some(db) = Fixture::open().await? else {
            return Ok(());
        };
        let owner = OwnerProbe::new(StatusCode::OK, r#"{"deleted":3}"#);
        let harness = remote_fixture(&db, Some(owner.clone())).await?;
        let target = format!("{DELETE_PATH}?filter=first&filter=last&scope=history");
        let mut incoming = request(Method::DELETE, &target)?;
        let allowed = [
            (header::CONTENT_TYPE, "application/json"),
            (header::RANGE, "bytes=0-10"),
            (header::IF_NONE_MATCH, "\"history-fixture\""),
            (header::IF_MODIFIED_SINCE, "Wed, 21 Oct 2015 07:28:00 GMT"),
        ];
        for (name, value) in &allowed {
            incoming.headers_mut().insert(name.clone(), value.parse()?);
        }
        incoming
            .headers_mut()
            .insert("x-fixture-trace", "caller-side".parse()?);
        *incoming.body_mut() = Body::from("test-only request body");
        assert_eq!(
            delete(&harness, incoming).await?,
            (StatusCode::OK, json!({"deleted": 3})),
            "remote DELETE should use the configured owner"
        );
        assert_eq!(db.count(DELETE_KEY).await?, 2);
        assert_eq!(harness.python.calls(), 0);
        let requests = owner.take_requests();
        let [observed] = requests.as_slice() else {
            anyhow::bail!("expected one owner request, got {}", requests.len());
        };
        assert_eq!(observed.method, Method::DELETE);
        assert_eq!(observed.uri.path(), DELETE_PATH);
        let mut query = observed
            .uri
            .query()
            .expect("owner query")
            .split('&')
            .collect::<Vec<_>>();
        query.sort_unstable();
        assert_eq!(query, ["filter=last", "scope=history"]);
        assert!(observed.body.is_empty());
        assert_eq!(observed.headers.len(), allowed.len() + 1);
        for (name, value) in allowed {
            assert_eq!(observed.headers[name], value);
        }
        assert!(observed.headers.contains_key(HOP_HEADER));
        Ok(())
    }

    #[tokio::test]
    async fn remote_delete_missing_origin_is_generic_500() -> Result<()> {
        let Some(db) = Fixture::open().await? else {
            return Ok(());
        };
        let harness = remote_fixture(&db, None).await?;
        assert_eq!(
            delete(&harness, request(Method::DELETE, DELETE_PATH)?).await?,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Internal Server Error"})
            ),
            "remote DELETE without an owner needs a fixed error"
        );
        assert_eq!(db.count(DELETE_KEY).await?, 2);
        assert_eq!(harness.python.calls(), 0);
        Ok(())
    }

    async fn check_owner_failure(
        upstream_status: StatusCode,
        upstream_body: &'static str,
        status: StatusCode,
        detail: &str,
    ) -> Result<()> {
        let Some(db) = Fixture::open().await? else {
            return Ok(());
        };
        let owner = OwnerProbe::new(upstream_status, upstream_body);
        let harness = remote_fixture(&db, Some(owner.clone())).await?;
        assert_eq!(
            delete(&harness, request(Method::DELETE, DELETE_PATH)?).await?,
            (status, json!({"detail": detail})),
            "remote DELETE should map the owner response to fixed details"
        );
        assert_eq!(db.count(DELETE_KEY).await?, 2);
        assert_eq!(harness.python.calls(), 0);
        assert_eq!(owner.take_requests().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn owner_401_omits_exception_sentinel() -> Result<()> {
        check_owner_failure(
            StatusCode::UNAUTHORIZED,
            r#"{"detail":"synthetic-auth-diagnostic"}"#,
            StatusCode::UNAUTHORIZED,
            AUTH_REFUSAL,
        )
        .await
    }

    #[tokio::test]
    async fn owner_502_omits_exception_sentinel() -> Result<()> {
        check_owner_failure(
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"detail":"synthetic-upstream-diagnostic"}"#,
            StatusCode::BAD_GATEWAY,
            "Daemon returned HTTP 503 for the files owner request",
        )
        .await
    }

    #[tokio::test]
    async fn remote_delete_rejects_a_non_object_owner_reply() -> Result<()> {
        check_owner_failure(
            StatusCode::OK,
            "[]",
            StatusCode::BAD_GATEWAY,
            "hub returned a non-object JSON body",
        )
        .await
    }
}

#[cfg(unix)]
mod node_history_owner {
    use gobby_core::bootstrap::parse_hub_database_bootstrap;
    use gobby_daemon::state::NodeServices;
    use gobby_projects::files_owner::HOP_HEADER;
    use tokio::sync::mpsc;

    use super::*;
    use crate::common::channel::{KEY, write_bootstrap};

    const QUERY: &str = "filter=first&filter=last";

    #[derive(Debug, PartialEq, Eq)]
    struct OwnerRequest {
        method: Method,
        path: String,
        query: Option<String>,
        owner_hop: bool,
    }

    async fn node_delete(
        native: bool,
        authorized: bool,
    ) -> Result<((StatusCode, Value), OwnerRequest)> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let home = tempfile::tempdir()?;
        let path = write_bootstrap(home.path(), &origin, None, None);
        let mut contents = std::fs::read_to_string(&path)?;
        if native {
            contents.push_str("front_door:\n  routes:\n    chat: native\n");
            std::fs::write(&path, &contents)?;
        }
        let bootstrap =
            parse_hub_database_bootstrap(&contents)?.ok_or_else(|| anyhow!("node bootstrap"))?;
        let (node, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())?
            .ok_or_else(|| anyhow!("node claim"))?;
        let door = FrontDoor::node(node, false);

        let (seen, mut observed) = mpsc::unbounded_channel();
        let hub = Router::new().fallback(move |request: Request<Body>| {
            let seen = seen.clone();
            async move {
                seen.send(OwnerRequest {
                    method: request.method().clone(),
                    path: request.uri().path().to_owned(),
                    query: request.uri().query().map(str::to_owned),
                    owner_hop: request.headers().contains_key(HOP_HEADER),
                })
                .expect("owner request observer");
                if request.headers().contains_key(header::AUTHORIZATION) {
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"deleted":3}"#,
                    )
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"detail":"Unauthorized"}"#,
                    )
                }
            }
        });
        let request = Request::delete(format!("{DELETE_PATH}?{QUERY}"));
        let request = if authorized {
            request.header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        } else {
            request
        }
        .body(Body::empty())?;
        let peer = SocketAddr::from(([127, 0, 0, 1], 49153));
        let server = tokio::spawn(async move { axum::serve(listener, hub).await });
        let response = timeout(TIMEOUT, async {
            reply(door.handle(request, peer, false).await).await
        })
        .await;

        server.abort();
        let response = response??;
        let owner_request = observed.try_recv()?;
        assert!(observed.try_recv().is_err(), "one request at the owner");
        Ok((response, owner_request))
    }

    #[tokio::test]
    async fn admitted_native_history_delete_uses_files_owner() -> Result<()> {
        let (response, observed) = node_delete(true, true).await?;
        assert_eq!(response, (StatusCode::OK, json!({"deleted": 3})));
        assert_eq!(
            observed,
            OwnerRequest {
                method: Method::DELETE,
                path: DELETE_PATH.to_owned(),
                query: Some("filter=last".to_owned()),
                owner_hop: true,
            },
            "an admitted native DELETE uses the dedicated files owner request"
        );
        Ok(())
    }

    #[tokio::test]
    async fn proxy_history_delete_keeps_generic_relay() -> Result<()> {
        let (response, observed) = node_delete(false, true).await?;
        assert_eq!(response, (StatusCode::OK, json!({"deleted": 3})));
        assert_eq!(observed.query.as_deref(), Some(QUERY));
        assert!(!observed.owner_hop);
        Ok(())
    }

    #[tokio::test]
    async fn history_delete_without_node_credential_keeps_hub_admission() -> Result<()> {
        let (response, observed) = node_delete(true, false).await?;
        assert_eq!(
            response,
            (StatusCode::UNAUTHORIZED, json!({"detail": "Unauthorized"}))
        );
        assert!(!observed.owner_hop);
        Ok(())
    }
}

#[tokio::test]
async fn history_confined_routes_still_proxy() -> Result<()> {
    let harness = Harness::open(
        None,
        AttachmentNamespace::Legacy,
        ConfinedHistory::PythonOwned,
        None,
    )
    .await?;
    let family: &dyn RouteFamily<FrontDoorState> = &CHAT;
    for method in [Method::GET, Method::DELETE] {
        let request = confined_request(method, FULL_PATH)?;
        let (parts, body) = request.into_parts();
        assert!(
            !family.claims(&parts),
            "S3 pending must leave confined history Python-owned"
        );
        assert_eq!(
            harness
                .call(
                    &[&CHAT],
                    Some(RouteBackend::Native),
                    Request::from_parts(parts, body)
                )
                .await?,
            (StatusCode::OK, json!(BACKEND_BODY)),
        );
    }
    assert_eq!(harness.python.calls(), 2);
    Ok(())
}

#[tokio::test]
async fn history_defaults_proxy() -> Result<()> {
    let harness = Harness::native(None, AttachmentNamespace::Legacy).await?;
    for method in [Method::GET, Method::DELETE] {
        assert_eq!(
            harness
                .call(FAMILIES, None, request(method, FULL_PATH)?)
                .await?,
            (StatusCode::OK, json!(BACKEND_BODY)),
        );
    }
    assert_eq!(harness.python.calls(), 2);
    let family = FAMILIES.iter().find(|family| family.name() == "chat");
    assert!(
        family.is_some(),
        "the production chat family must be registered"
    );
    assert_eq!(
        family.map(|family| family.default_backend()),
        Some(RouteBackend::Proxy)
    );
    Ok(())
}

#[tokio::test]
async fn history_compare_never_reexecutes_delete() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(DELETE_SQL).await?;
    db.client
        .batch_execute(
            "CREATE SEQUENCE chat_history_delete_calls;
         GRANT USAGE ON SEQUENCE chat_history_delete_calls TO gobby_daemon_runtime;
         CREATE FUNCTION count_chat_history_delete() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM nextval('chat_history_delete_calls'); RETURN NULL; END; $$;
         CREATE TRIGGER chat_history_delete_count AFTER DELETE ON chat_messages
         FOR EACH STATEMENT EXECUTE FUNCTION count_chat_history_delete();",
        )
        .await?;
    let harness = Harness::open(
        Some(Arc::clone(&db.pool)),
        AttachmentNamespace::Legacy,
        ConfinedHistory::PythonOwned,
        Some(Arc::clone(&db.pool)),
    )
    .await?;
    let (method, target, status, body) = corpus(DELETE)?;
    assert_eq!(
        harness
            .call(
                FAMILIES,
                Some(RouteBackend::Compare),
                request(method, &target)?
            )
            .await?,
        (status, body)
    );
    assert_eq!(harness.python.calls(), 1);
    let counter = db
        .client
        .query_one(
            "SELECT last_value, is_called FROM chat_history_delete_calls",
            &[],
        )
        .await?;
    assert_eq!(
        (counter.get::<_, i64>(0), counter.get::<_, bool>(1)),
        (1, true)
    );
    assert_eq!(db.count(DELETE_KEY).await?, 0);
    assert_eq!(db.count("corpus-chat-kept").await?, 1);

    let records = std::fs::read_to_string(log_path(harness.home.path())).unwrap_or_default();
    let entries = records
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    assert_eq!(
        entries.len(),
        1,
        "DELETE must reach the compare write policy"
    );
    assert_eq!(entries[0]["path"], DELETE_PATH);
    assert_eq!(entries[0]["method"], "DELETE");
    assert_eq!(entries[0]["proxied_status"], 200);
    assert!(entries[0]["native_status"].is_null());
    Ok(())
}

#[tokio::test]
async fn history_db_error_does_not_echo_sql() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    db.client.batch_execute(FULL_SQL).await?;
    db.client.batch_execute(
        "ALTER TABLE chat_messages RENAME TO original_chat_messages;
         CREATE FUNCTION reject_chat_history_read() RETURNS boolean LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'chat-history-sql-sentinel'; END; $$;
         CREATE VIEW chat_messages AS SELECT * FROM original_chat_messages WHERE reject_chat_history_read();
         GRANT SELECT ON chat_messages TO gobby_daemon_runtime;",
    ).await?;
    let harness = Harness::native(Some(Arc::clone(&db.pool)), AttachmentNamespace::Legacy).await?;
    let (status, body) = harness.operator(Method::GET, FULL_PATH).await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body.to_string().contains("chat-history-sql-sentinel"));
    assert_eq!(
        body,
        json!({"status": "error", "message": "Internal server error", "error_logged": true})
    );
    Ok(())
}

#[tokio::test]
async fn history_missing_pool_preserves_session_manager_detail() -> Result<()> {
    let harness = Harness::native(None, AttachmentNamespace::Legacy).await?;
    assert_eq!(
        harness.operator(Method::GET, FULL_PATH).await?,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Session manager not available"})
        ),
    );
    Ok(())
}

const PROJECTION: &str = "/api/chat/history-attachment-projection/messages";
const PROJECTION_KEY: &str = "history-attachment-projection";
const MESSAGE_ID: &str = "5bc9501a-af94-4f12-8adc-94bd44d23e01";
const CONVERSATION_ATTACHMENT: &str = "9c70d02b-68d0-4293-8a03-99aad02bb801";
const MESSAGE_ATTACHMENT: &str = "9c70d02b-68d0-4293-8a03-99aad02bb802";
const UNPUBLISHED_ATTACHMENT: &str = "9c70d02b-68d0-4293-8a03-99aad02bb803";
const FOREIGN_ATTACHMENT: &str = "9c70d02b-68d0-4293-8a03-99aad02bb804";
const MISSING_ATTACHMENT: &str = "9c70d02b-68d0-4293-8a03-99aad02bb805";

fn old_content(id: &str) -> String {
    format!("/api/chat/attachments/{id}/content")
}

fn attachment(id: &str, content_url: &str) -> Value {
    json!({
        "type": "attachment",
        "attachment": {"id": id, "content_url": content_url, "filename": "image.png"},
    })
}

async fn seed_projection(db: &Fixture, path: &Path, blocks: &Value) -> Result<()> {
    let stored_path = path.to_str().expect("UTF-8 fixture path");
    std::fs::write(path, b"unchanged attachment bytes")?;
    db.client
        .batch_execute(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ('ea47971f-2322-4894-a876-25d6cd9af601', 'chat@example.test', 'Chat', 'fixture');
         INSERT INTO machines (id, owner_user_id)
         VALUES ('ea47971f-2322-4894-a876-25d6cd9af601', 'ea47971f-2322-4894-a876-25d6cd9af601');
         INSERT INTO projects (id, name)
         VALUES ('ea47971f-2322-4894-a876-25d6cd9af602', 'Chat');",
        )
        .await?;
    for (id, conversation, message, published) in [
        (CONVERSATION_ATTACHMENT, Some(PROJECTION_KEY), None, true),
        (MESSAGE_ATTACHMENT, None, Some(MESSAGE_ID), true),
        (UNPUBLISHED_ATTACHMENT, Some(PROJECTION_KEY), None, false),
        (
            FOREIGN_ATTACHMENT,
            Some("different-conversation"),
            None,
            true,
        ),
    ] {
        db.client.execute(
            "INSERT INTO chat_attachments (id, machine_id, project_id, conversation_id, message_id,
                filename, mime_type, size_bytes, local_path, bound_at, published)
             VALUES ($1::text::uuid, 'ea47971f-2322-4894-a876-25d6cd9af601',
                'ea47971f-2322-4894-a876-25d6cd9af602', $2, $3,
                'image.png', 'image/png', 26, $4, now(), $5)",
            &[&id, &conversation, &message, &stored_path, &published],
        ).await?;
    }
    db.client
        .execute(
            "INSERT INTO chat_messages (id, conversation_id, role, seq, content_blocks_json)
         VALUES ($1::text::uuid, $2, 'agent', 1, $3::text::jsonb)",
            &[&MESSAGE_ID, &PROJECTION_KEY, &blocks.to_string()],
        )
        .await?;
    Ok(())
}

async fn stored_blocks(db: &Fixture) -> Result<Value> {
    let row = db
        .client
        .query_one(
            "SELECT content_blocks_json::text FROM chat_messages WHERE id = $1::text::uuid",
            &[&MESSAGE_ID],
        )
        .await?;
    Ok(serde_json::from_str(row.try_get(0)?)?)
}

#[tokio::test]
async fn history_canonical_attachment_urls_use_the_stored_binding() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let harness =
        Harness::native(Some(Arc::clone(&db.pool)), AttachmentNamespace::Canonical).await?;
    let path = harness.home.path().join("nonpublic-locator.png");
    let original = json!([
        attachment(CONVERSATION_ATTACHMENT, &old_content(CONVERSATION_ATTACHMENT)),
        attachment(MESSAGE_ATTACHMENT, &old_content(MESSAGE_ATTACHMENT)),
        {"type": "text", "text": "keep this sibling"},
    ]);
    seed_projection(&db, &path, &original).await?;
    let (status, body) = harness.operator(Method::GET, PROJECTION).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["messages"][0]["content_blocks"],
        json!([
            attachment(CONVERSATION_ATTACHMENT, "/api/hub/chat/attachments/9c70d02b-68d0-4293-8a03-99aad02bb801/content"),
            attachment(MESSAGE_ATTACHMENT, "/api/hub/chat/attachments/9c70d02b-68d0-4293-8a03-99aad02bb802/content"),
            {"type": "text", "text": "keep this sibling"},
        ])
    );
    assert!(!body.to_string().contains("nonpublic-locator.png"));
    assert_eq!(stored_blocks(&db).await?, original);
    assert_eq!(std::fs::read(path)?, b"unchanged attachment bytes");
    Ok(())
}

#[tokio::test]
async fn history_projection_leaves_malformed_or_unrelated_json_intact() -> Result<()> {
    let Some(db) = Fixture::open().await? else {
        return Ok(());
    };
    let harness =
        Harness::native(Some(Arc::clone(&db.pool)), AttachmentNamespace::Canonical).await?;
    let url = old_content(CONVERSATION_ATTACHMENT);
    let upper = CONVERSATION_ATTACHMENT.to_uppercase();
    let malformed = json!([
        null, 17, {"type": "attachment", "attachment": "not an object"},
        {"type": "attachment", "attachment": {"content_url": url}},
        {"type": "attachment", "attachment": {"id": CONVERSATION_ATTACHMENT, "content_url": 17}},
        {"type": "text", "attachment": {"id": CONVERSATION_ATTACHMENT, "content_url": url}},
        attachment(CONVERSATION_ATTACHMENT, &format!("{url}?v=1")),
        attachment(CONVERSATION_ATTACHMENT, &format!("{url}#preview")),
        attachment(CONVERSATION_ATTACHMENT, &format!("https://attachments.example{url}")),
        attachment(CONVERSATION_ATTACHMENT, &url.replacen("9c70", "%39c70", 1)),
        attachment(&upper, &old_content(&upper)),
        attachment(CONVERSATION_ATTACHMENT, &old_content(MESSAGE_ATTACHMENT)),
        attachment(FOREIGN_ATTACHMENT, &old_content(FOREIGN_ATTACHMENT)),
        attachment(UNPUBLISHED_ATTACHMENT, &old_content(UNPUBLISHED_ATTACHMENT)),
        attachment(MISSING_ATTACHMENT, &old_content(MISSING_ATTACHMENT)),
    ]);
    seed_projection(
        &db,
        &harness.home.path().join("stored-attachment.png"),
        &malformed,
    )
    .await?;
    let not_a_list = attachment(CONVERSATION_ATTACHMENT, &url);
    db.client
        .execute(
            "INSERT INTO chat_messages (id, conversation_id, role, seq, content_blocks_json)
         VALUES (gen_random_uuid(), $1, 'agent', 2, $2::text::jsonb),
                (gen_random_uuid(), $1, 'agent', 3, '\"invalid inner JSON\"')",
            &[&PROJECTION_KEY, &not_a_list.to_string()],
        )
        .await?;
    let (status, body) = harness.operator(Method::GET, PROJECTION).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["messages"][0]["content_blocks"], malformed);
    assert_eq!(body["messages"][1]["content_blocks"], not_a_list);
    assert_eq!(body["messages"][2]["content_blocks"], json!([]));
    assert_eq!(stored_blocks(&db).await?, malformed);
    Ok(())
}

/// The two admitted callers that carry no history authority, with a label each.
fn bearer_only_callers() -> Vec<(&'static str, Caller)> {
    let claims = AgentClaims {
        kind: "agent_run".into(),
        session_id: "chat-bearer-session".into(),
        project_id: "chat-bearer-project".into(),
        machine_id: "chat-bearer-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    };
    let grant = managed_direct_grant(
        "chat-bearer-project",
        "chat-bearer-machine",
        &DirectConnections::postgres("postgresql://grant@127.0.0.1:1/grant"),
    );
    vec![
        ("agent renewal", Caller::AgentRenewal(claims.clone())),
        (
            "runtime grant",
            Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
                principal: grant.principal.clone(),
                grant,
                bearer: GrantBearer::Agent(claims),
            })),
        ),
    ]
}

// A renewal bearer and a runtime grant carry no history authority: the family claims
// neither, and its router answers them the shared not-found before any pool access
// (with no pool, a served request would answer 503).
#[tokio::test]
async fn history_renewal_and_grant_callers_get_no_native_history() -> Result<()> {
    let harness = Harness::native(None, AttachmentNamespace::Legacy).await?;
    let family: &dyn RouteFamily<FrontDoorState> = &CHAT;
    for (label, caller) in bearer_only_callers() {
        for method in [Method::GET, Method::DELETE] {
            let mut request = request(method.clone(), FULL_PATH)?;
            request
                .extensions_mut()
                .insert(Admission::Admitted(caller.clone()));
            let (parts, body) = request.into_parts();
            assert!(
                !family.claims(&parts),
                "{method} must stay on Python for the {label} caller"
            );
            let mut router = family.router().with_state(harness.state.clone());
            let response =
                timeout(TIMEOUT, router.call(Request::from_parts(parts, body))).await??;
            assert_eq!(
                reply(response).await?,
                (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})),
                "{method} for the {label} caller"
            );
        }
    }
    assert_eq!(harness.python.calls(), 0);
    Ok(())
}

#[cfg(unix)]
mod attachment_hygiene {
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::DirBuilderExt;

    use chrono::{DateTime, Utc};
    use gobby_chat::sweep::StaleUploads;
    use gobby_core::periodic::NativeStop;
    use gobby_projects::attachments::cleanup::{
        AttachmentOwner, CleanupOutcome, CleanupScope, remove_owned_attachment,
    };
    use tokio::sync::watch;
    use uuid::Uuid;

    use super::*;

    const PROJECT: &str = "cc9c2f66-af89-45e3-ba50-78e66881751b";
    const CUTOFF: &str = "2020-01-02T00:00:00Z";
    const OLD: &str = "2020-01-01T00:00:00Z";
    const TERMINAL: &str = "hygiene-terminal-conversation";
    const BYTES: &[u8] = b"stale upload fixture";

    type ClaimState = (Option<String>, Option<String>);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SweepHome {
        Available,
        Unconfigured,
        MissingDirectory,
    }

    async fn claim_state(db: &Fixture, id: &str) -> Result<Option<ClaimState>> {
        let row = db
            .client
            .query_opt(
                "SELECT claim_token::text, claimed_at::text FROM chat_attachments
                 WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?;
        Ok(row.map(|row| (row.get(0), row.get(1))))
    }

    async fn seed_sweep_world(db: &Fixture) -> Result<()> {
        db.client
            .batch_execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('cc9c2f66-af89-45e3-ba50-78e66881751a', 'sweep@example.test', 'Sweep', 'fixture');
                 INSERT INTO machines (id, owner_user_id)
                 VALUES ('cc9c2f66-af89-45e3-ba50-78e66881751a', 'cc9c2f66-af89-45e3-ba50-78e66881751a');
                 INSERT INTO projects (id, name)
                 VALUES ('cc9c2f66-af89-45e3-ba50-78e66881751b', 'Sweep');
                 INSERT INTO chat_attachment_cleanup_fences (scope_kind, scope_id, state)
                 VALUES ('conversation', 'hygiene-terminal-conversation', 'terminal');",
            )
            .await?;
        Ok(())
    }

    async fn check_sweep(
        namespace: AttachmentNamespace,
        directory: &str,
        files_home: SweepHome,
    ) -> Result<()> {
        let Some(db) = Fixture::open().await? else {
            return Ok(());
        };
        seed_sweep_world(&db).await?;

        let home = tempfile::tempdir()?;
        let root = home.path().join("files");
        DirBuilder::new().mode(0o700).create(&root)?;
        let size = i32::try_from(BYTES.len())?;
        let mut fixtures = Vec::new();
        for (label, published, created, claimed, live_claim, conversation, eligible) in [
            (
                "expired unpublished",
                false,
                OLD,
                Some(OLD),
                false,
                None,
                true,
            ),
            ("expired unbound", true, OLD, None, false, None, true),
            ("at cutoff", true, CUTOFF, None, false, None, false),
            ("live claim", true, OLD, None, true, None, false),
            (
                "terminal bound",
                true,
                OLD,
                None,
                false,
                Some(TERMINAL),
                false,
            ),
            (
                "ambiguous unpublished",
                false,
                OLD,
                None,
                false,
                None,
                false,
            ),
        ] {
            let id = Uuid::new_v4().to_string();
            let token = (claimed.is_some() || live_claim).then(|| Uuid::new_v4().to_string());
            let parent = format!("{directory}/{PROJECT}/{}/{id}", &id[..2]);
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root.join(&parent))?;
            let locator = format!("{parent}/fixture.png");
            let path = root.join(&locator);
            fs::write(&path, BYTES)?;
            db.client
                .execute(
                    "INSERT INTO chat_attachments (id, machine_id, project_id, filename, mime_type,
                        size_bytes, local_path, published, created_at, claim_token, claimed_at,
                        conversation_id, bound_at)
                     VALUES ($1::text::uuid, 'cc9c2f66-af89-45e3-ba50-78e66881751a', $2::text::uuid,
                        'fixture.png', 'image/png', $3, $4, $5, $6::text::timestamptz,
                        $7::text::uuid, CASE WHEN $8 THEN clock_timestamp() ELSE $9::text::timestamptz END,
                        $10::text, CASE WHEN $10::text IS NULL THEN NULL ELSE $6::text::timestamptz END)",
                    &[&id, &PROJECT, &size, &locator, &published, &created, &token, &live_claim,
                      &claimed, &conversation],
                )
                .await?;
            let claim = claim_state(&db, &id).await?;
            assert!(claim.is_some(), "seeded {label} row");
            assert_eq!(fs::read(&path)?, BYTES, "seeded {label} file");
            fixtures.push((label, id, path, claim, eligible));
        }

        let mut bootstrap = "datastore_mode: local\n".to_owned();
        if files_home != SweepHome::Unconfigured {
            bootstrap.push_str(&format!("files_home: {}\n", json!(root)));
        }
        let harness = Harness::open_with_bootstrap(
            Some(Arc::clone(&db.pool)),
            namespace,
            ConfinedHistory::default(),
            None,
            &bootstrap,
        )
        .await?;
        let sweep = StaleUploads::new(Arc::clone(&db.pool), &harness.state.context);
        let retained_root = home.path().join("retained-files");
        if files_home == SweepHome::MissingDirectory {
            fs::rename(&root, &retained_root)?;
            assert!(!root.try_exists()?, "the configured files home is missing");
        }
        let cutoff = CUTOFF.parse::<DateTime<Utc>>()?;
        let (_sender, receiver) = watch::channel(false);
        let removed = timeout(TIMEOUT, sweep.sweep(cutoff, &NativeStop(receiver))).await??;
        let available = files_home == SweepHome::Available;
        assert_eq!(removed, if available { 2 } else { 0 });
        if files_home == SweepHome::MissingDirectory {
            assert!(!root.try_exists()?, "the sweep left the missing home alone");
            fs::rename(&retained_root, &root)?;
        }

        for (label, id, path, claim, eligible) in fixtures {
            if eligible && available {
                assert_eq!(claim_state(&db, &id).await?, None, "removed {label} row");
                assert!(!path.try_exists()?, "removed {label} file");
            } else {
                let expected = if eligible && files_home == SweepHome::MissingDirectory {
                    // Failed cleanup releases its claim and preserves the age of an abandoned upload.
                    claim.map(|(_, claimed_at)| (None, claimed_at))
                } else {
                    claim
                };
                assert_eq!(claim_state(&db, &id).await?, expected, "kept {label} row");
                assert_eq!(fs::read(&path)?, BYTES, "kept {label} file");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn sweep_deletes_only_stale_uploads_in_the_legacy_layout() -> Result<()> {
        check_sweep(
            AttachmentNamespace::Legacy,
            "_personal/attachments",
            SweepHome::Available,
        )
        .await
    }

    #[tokio::test]
    async fn sweep_deletes_only_stale_uploads_in_the_canonical_layout() -> Result<()> {
        check_sweep(
            AttachmentNamespace::Canonical,
            "attachments",
            SweepHome::Available,
        )
        .await
    }

    #[tokio::test]
    async fn sweep_without_files_home_keeps_rows_and_files_in_both_layouts() -> Result<()> {
        check_sweep(
            AttachmentNamespace::Legacy,
            "_personal/attachments",
            SweepHome::Unconfigured,
        )
        .await?;
        check_sweep(
            AttachmentNamespace::Canonical,
            "attachments",
            SweepHome::Unconfigured,
        )
        .await
    }

    #[tokio::test]
    async fn sweep_missing_files_home_releases_claims_and_retains_attachments() -> Result<()> {
        check_sweep(
            AttachmentNamespace::Legacy,
            "_personal/attachments",
            SweepHome::MissingDirectory,
        )
        .await?;
        check_sweep(
            AttachmentNamespace::Canonical,
            "attachments",
            SweepHome::MissingDirectory,
        )
        .await
    }

    #[tokio::test]
    async fn sweep_rechecks_claim_and_binding_before_cleanup() -> Result<()> {
        let Some(db) = Fixture::open().await? else {
            return Ok(());
        };
        seed_sweep_world(&db).await?;
        let home = tempfile::tempdir()?;
        let root = home.path().join("files");
        DirBuilder::new().mode(0o700).create(&root)?;
        let project_id = Uuid::parse_str(PROJECT)?;
        let cutoff = CUTOFF.parse::<DateTime<Utc>>()?;
        let size = i32::try_from(BYTES.len())?;
        let candidates = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let [leased, bound, unchanged] = candidates.map(|id| id.to_string());
        let locator = |id: &str| format!("attachments/{PROJECT}/{}/{id}/fixture.png", &id[..2]);
        for id in [&leased, &bound, &unchanged] {
            let relative = locator(id);
            let path = root.join(&relative);
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path.parent().expect("the fixture file has a parent"))?;
            fs::write(&path, BYTES)?;
            db.client
                .execute(
                    "INSERT INTO chat_attachments (id, machine_id, project_id, filename, mime_type,
                    size_bytes, local_path, published, created_at)
                     VALUES ($1::text::uuid, 'cc9c2f66-af89-45e3-ba50-78e66881751a', $2::text::uuid,
                        'fixture.png', 'image/png', $3, $4, TRUE, $5::text::timestamptz)",
                    &[id, &PROJECT, &size, &relative, &OLD],
                )
                .await?;
        }

        // The seeded IDs start out eligible. Commit the owner state changes before handing
        // those same candidates to the cleanup boundary.
        let token = Uuid::new_v4().to_string();
        let claimed = db
            .client
            .query_one(
                "UPDATE chat_attachments SET claim_token = $2::text::uuid, claimed_at = clock_timestamp()
                 WHERE id = $1::text::uuid RETURNING claim_token::text, claimed_at::text",
                &[&leased, &token],
            )
            .await?;
        let expected_lease: ClaimState = (claimed.get(0), claimed.get(1));
        assert_eq!(expected_lease.0.as_deref(), Some(token.as_str()));
        assert!(expected_lease.1.is_some());
        assert_eq!(
            db.client
                .execute(
                    "UPDATE chat_attachments SET conversation_id = $2, bound_at = clock_timestamp()
                     WHERE id = $1::text::uuid",
                    &[&bound, &TERMINAL],
                )
                .await?,
            1
        );

        let owner = AttachmentOwner {
            pool: &db.pool,
            files_home: Some(&root),
            namespace: AttachmentNamespace::Canonical,
        };
        for (id, expected) in candidates.into_iter().zip([
            CleanupOutcome::Ineligible,
            CleanupOutcome::Ineligible,
            CleanupOutcome::Removed,
        ]) {
            let result = timeout(
                TIMEOUT,
                remove_owned_attachment(
                    &owner,
                    id,
                    project_id,
                    CleanupScope::StaleUpload { cutoff },
                ),
            )
            .await??;
            assert_eq!(result, expected, "candidate {id}");
        }
        assert_eq!(claim_state(&db, &leased).await?, Some(expected_lease));
        assert_eq!(claim_state(&db, &bound).await?, Some((None, None)));
        let stored_binding: Option<String> = db
            .client
            .query_one(
                "SELECT conversation_id FROM chat_attachments WHERE id = $1::text::uuid",
                &[&bound],
            )
            .await?
            .get(0);
        assert_eq!(stored_binding.as_deref(), Some(TERMINAL));
        for id in [&leased, &bound] {
            assert_eq!(fs::read(root.join(locator(id)))?, BYTES);
        }
        assert_eq!(claim_state(&db, &unchanged).await?, None);
        assert!(!root.join(locator(&unchanged)).try_exists()?);
        Ok(())
    }

    #[test]
    fn sweep_loses_expired_claim_at_renewal() -> Result<()> {
        let holder_runtime = || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(1)
                .enable_all()
                .build()
        };
        let former_runtime = holder_runtime()?;
        let next_runtime = holder_runtime()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let Some(db) = Fixture::open().await? else {
                    return Ok(());
                };
                seed_sweep_world(&db).await?;
                let home = tempfile::tempdir()?;
                let files_root = home.path().join("files");
                DirBuilder::new().mode(0o700).create(&files_root)?;
                let id = Uuid::new_v4();
                let project = Uuid::parse_str(PROJECT)?;
                let id_text = id.to_string();
                let relative = format!(
                    "attachments/{PROJECT}/{}/{id}/fixture.png",
                    &id_text[..2]
                );
                let path = files_root.join(&relative);
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(path.parent().context("attachment fixture parent")?)?;
                fs::write(&path, BYTES)?;
                let size = i32::try_from(BYTES.len())?;
                db.client
                    .execute(
                        "INSERT INTO chat_attachments (id, machine_id, project_id, filename, mime_type,
                           size_bytes, local_path, published, created_at)
                         VALUES ($1, 'cc9c2f66-af89-45e3-ba50-78e66881751a', $2,
                           'fixture.png', 'image/png', $3, $4, TRUE, $5::text::timestamptz)",
                        &[&id, &project, &size, &relative, &OLD],
                    )
                    .await?;
                let cutoff = CUTOFF.parse::<DateTime<Utc>>()?;

                // Occupy the holder's only blocking thread so claim can finish, but opening
                // the files and renewing cannot proceed until this fixture releases it.
                let start_holder = |runtime: &tokio::runtime::Runtime| {
                    let (release, parked) = std::sync::mpsc::channel::<()>();
                    runtime.spawn_blocking(move || {
                        let _ = parked.recv();
                    });
                    let pool = Arc::clone(&db.pool);
                    let root = files_root.clone();
                    let cleanup = runtime.spawn(async move {
                        let owner = AttachmentOwner {
                            pool: &pool,
                            files_home: Some(&root),
                            namespace: AttachmentNamespace::Canonical,
                        };
                        remove_owned_attachment(&owner, id, project, CleanupScope::StaleUpload { cutoff })
                            .await
                    });
                    (release, cleanup)
                };
                let wait_for_claim = async |previous: Option<String>| {
                    timeout(TIMEOUT, async {
                        loop {
                            if let Some((Some(token), age)) = claim_state(&db, &id_text).await?
                                && Some(&token) != previous.as_ref()
                            {
                                return Ok::<_, anyhow::Error>((Some(token), age));
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .context("cleanup holder did not claim the fixture row")?
                };

                let (release_former, former) = start_holder(&former_runtime);
                let (former_token, _) = wait_for_claim(None).await?;
                assert_eq!(
                    db.client
                        .execute(
                            "UPDATE chat_attachments SET claimed_at = $2::text::timestamptz WHERE id = $1",
                            &[&id, &OLD],
                        )
                        .await?,
                    1
                );
                let (release_next, next) = start_holder(&next_runtime);
                let next_claim = wait_for_claim(former_token).await?;

                drop(release_former);
                assert_eq!(timeout(TIMEOUT, former).await???, CleanupOutcome::Refused);
                assert_eq!(claim_state(&db, &id_text).await?, Some(next_claim));
                assert_eq!(fs::read(&path)?, BYTES);

                drop(release_next);
                assert_eq!(timeout(TIMEOUT, next).await???, CleanupOutcome::Removed);
                assert_eq!(claim_state(&db, &id_text).await?, None);
                assert!(!path.try_exists()?);
                Ok(())
            })
    }
}
