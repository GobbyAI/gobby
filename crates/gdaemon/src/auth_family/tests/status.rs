//! Which database errors are a hub outage: `is_pool_unavailable`
//! (`src/gobby/storage/hub/postgres_pool.py:114-142`) over the errors the native pool and driver
//! give.
//!
//! Every driver error here is one the driver itself made, from a scripted server over an
//! in-memory stream or from a connect that fails. Every expectation is what Python's function
//! answers for psycopg's error in the same situation.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::StatusCode;
use deadpool_postgres::HookError;
use deadpool_postgres::tokio_postgres::config::SslMode;
use deadpool_postgres::tokio_postgres::{Config, Error, NoTls};
use gobby_core::postgres_pool::{Pool, PoolError, PoolSettings, TransactionError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};

use crate::auth_family::status::{global_handler_answer, pool_unavailable};

/// A message header of type `R` whose length, 1, is below the protocol's minimum of 4.
const BAD_LENGTH: &[u8] = b"R\0\0\0\x01";
/// The start of a 64-byte message.
const PARTIAL_MESSAGE: &[u8] = b"R\0\0\0\x40abc";

/// A read half whose every read fails as a socket the peer reset does.
struct Reset;

impl AsyncRead for Reset {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
    }
}

/// One backend message of type `tag`.
fn message(tag: u8, body: &[u8]) -> Vec<u8> {
    let length = i32::try_from(body.len() + 4).expect("the length fits an i32");
    let mut message = vec![tag];
    message.extend_from_slice(&length.to_be_bytes());
    message.extend_from_slice(body);
    message
}

fn config() -> Config {
    let mut config = Config::new();
    config.user("gobby_test").ssl_mode(SslMode::Disable);
    config
}

/// The error a startup ends with when the server's side of it is `server`.
async fn startup_error(server: impl AsyncRead + Unpin) -> Error {
    let stream = tokio::io::join(server, tokio::io::sink());
    match config().connect_raw(stream, NoTls).await {
        Ok(_) => panic!("the scripted startup completed"),
        Err(error) => error,
    }
}

/// The error `query` ends with when the server, after a good startup, answers it with `reply`
/// and hangs up.
async fn query_error(query: &str, reply: &[u8]) -> Error {
    let (client_end, mut server) = tokio::io::duplex(4096);
    let startup = [message(b'R', &[0; 4]), message(b'Z', b"I")].concat();
    server.write_all(&startup).await.expect("answer startup");
    let (client, connection) = config()
        .connect_raw(client_end, NoTls)
        .await
        .expect("the scripted startup completes");
    let connection = tokio::spawn(connection);
    let mut request = [0; 1024];
    let sent = server.read(&mut request).await.expect("read the startup");
    assert_ne!(sent, 0, "the startup");
    let hangs_up = async {
        let sent = server.read(&mut request).await.expect("read the query");
        assert_ne!(sent, 0, "the query, or the end of the session");
        server.write_all(reply).await.expect("answer the query");
        drop(server);
    };
    let query = async {
        let result = client.query(query, &[]).await;
        // A query refused before it was sent leaves the server reading, so end its stream.
        drop(client);
        result
    };
    let (result, ()) = tokio::join!(query, hangs_up);
    // Its own error is the connection task's alone; the query already has its answer.
    let _ = connection.await.expect("the connection task ends");
    match result {
        Ok(_) => panic!("the scripted query succeeded"),
        Err(error) => error,
    }
}

/// The error of a server response with SQLSTATE `code`, whose text is an outage marker.
async fn server_error(code: &str) -> Error {
    let fields = format!("SFATAL\0C{code}\0Mconnection refused\0\0");
    let error = startup_error(message(b'E', fields.as_bytes()).as_slice()).await;
    assert_eq!(error.code().map(|state| state.code()), Some(code));
    error
}

async fn connect_error(target: &str) -> Error {
    match deadpool_postgres::tokio_postgres::connect(target, NoTls).await {
        Ok(_) => panic!("{target} accepted a connection"),
        Err(error) => error,
    }
}

fn outage(error: impl Into<anyhow::Error>) -> bool {
    pool_unavailable(&error.into())
}

/// Python knows a lost connection by its message
/// (`src/gobby/storage/hub/postgres_pool.py:95-107`, `:137-140`): `the connection is closed`,
/// `server closed the connection unexpectedly`, `could not receive data from server` or
/// `Connection refused`.
#[tokio::test]
async fn transport_loss_is_an_outage() {
    let hung_up = query_error("SELECT 1", b"").await;
    assert!(hung_up.is_closed(), "{hung_up:?}");
    assert!(outage(hung_up), "the server hung up on a query");
    let cut_off = query_error("SELECT 1", PARTIAL_MESSAGE).await;
    assert!(outage(cut_off), "the server hung up inside its answer");

    for (name, error) in [
        ("hung up", startup_error(tokio::io::empty()).await),
        ("hung up inside", startup_error(PARTIAL_MESSAGE).await),
        ("reset", startup_error(Reset).await),
        // Nothing listens on this port.
        (
            "refused",
            connect_error("host=127.0.0.1 port=9 user=gobby_test").await,
        ),
    ] {
        assert_eq!(error.code(), None, "{name}");
        let error = anyhow::Error::from(error).context("an outer error");
        assert!(outage(error), "{name}");
    }
}

/// An error with no SQLSTATE and no outage marker is permanent
/// (`src/gobby/storage/hub/postgres_pool.py:126-140`). psycopg's errors for an answer that breaks
/// the protocol are not even an `OperationalError`, the only class whose message Python reads.
#[tokio::test]
async fn protocol_parse_and_encode_errors_are_not_outages() {
    // ParseComplete, a ParameterDescription that announces one parameter and holds none, NoData.
    let malformed = [
        message(b'1', b""),
        message(b't', &[0, 1]),
        message(b'n', b""),
    ]
    .concat();
    for (name, error, text) in [
        (
            "unexpected message",
            query_error("SELECT 1", &message(b'Z', b"I")).await,
            "unexpected message from server",
        ),
        (
            "malformed message",
            query_error("SELECT 1", &malformed).await,
            "error parsing response from server",
        ),
        (
            "query with a NUL",
            query_error("SELECT '\0'", b"").await,
            "error encoding message to server",
        ),
        (
            "lost synchronization",
            startup_error(BAD_LENGTH).await,
            "error communicating with the server",
        ),
        (
            "no such socket",
            connect_error("host=/gobby-no-such-directory user=gobby_test").await,
            "error connecting to server",
        ),
    ] {
        assert_eq!(error.to_string(), text, "{name}");
        assert!(!outage(error), "{name}");
    }
    assert!(
        !outage(anyhow::anyhow!("connection refused")),
        "a marker in an error that is not the driver's"
    );
}

/// Python's pool gives `PoolTimeout` when no connection came in time, an outage whatever kept it
/// (`src/gobby/storage/hub/postgres_pool.py:126-127`, `:169-175`). Its workers retry a connection
/// the server refuses or that cannot take the runtime role, so those checkouts time out too
/// (`src/gobby/storage/hub/postgres.py:88-110`). The native pool names them instead of waiting.
#[tokio::test]
async fn pool_timeout_is_an_outage() {
    // Accepts connections in its backlog and never answers one.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a port");
    let port = silent.local_addr().expect("the bound port").port();
    let pool = Pool::build(
        &format!("postgresql://gobby_test:gobby_test@127.0.0.1:{port}/gobby_test?sslmode=disable"),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-auth-status-test".into(),
            acquire_timeout: Duration::from_millis(50),
        },
    )
    .expect("a pool");
    let timeout = match pool.get().await {
        Ok(_) => panic!("a silent server gave a connection"),
        Err(error) => error,
    };
    assert!(matches!(timeout, PoolError::AcquireTimeout), "{timeout:?}");
    assert!(outage(timeout), "pool timeout");

    let endpoint = || "127.0.0.1:60892".to_owned();
    assert!(
        outage(PoolError::Unavailable {
            endpoint: endpoint(),
            source: server_error("28P01").await,
        }),
        "a connection the server refuses"
    );
    assert!(
        outage(PoolError::RuntimeRoleUnavailable {
            endpoint: endpoint(),
            source: HookError::message("pooled session runs as another role"),
        }),
        "a connection without the runtime role"
    );
}

#[tokio::test]
async fn write_pool_outage_keeps_global_503() {
    let error = TransactionError::Pool(PoolError::AcquireTimeout).into();
    let reply = global_handler_answer("POST", "/api/auth/logout", &error);

    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(reply.into_body(), 256)
        .await
        .expect("read the outage response");
    assert_eq!(
        body.as_ref(),
        br#"{"status":"error","message":"Hub temporarily unavailable"}"#
    );
}

/// Python's `PoolClosed` is not a `PoolTimeout`, has no SQLSTATE, and its message,
/// `the pool 'pool-1' is already closed`, holds no marker
/// (`src/gobby/storage/hub/postgres_pool.py:95-107`, `:126-140`).
#[test]
fn closed_pool_is_not_an_outage() {
    assert!(!outage(PoolError::Closed));
}

#[tokio::test]
async fn uncaught_database_error_omits_postgres_detail() {
    use std::sync::Mutex;

    const MARKER: &str = "synthetic-private-row-value";
    let fields = format!("SERROR\0C23505\0Mduplicate key\0D{MARKER}\0\0");
    let error = query_error("SELECT 1", &message(b'E', fields.as_bytes())).await;
    assert_eq!(
        error.as_db_error().and_then(|error| error.detail()),
        Some(MARKER)
    );

    let dir = tempfile::tempdir().expect("isolated log directory");
    let path = dir.path().join("uncaught.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(
            std::fs::File::create_new(&path).expect("fixture log file"),
        ))
        .finish();
    let error = anyhow::Error::new(TransactionError::Server(error));
    let reply = tracing::subscriber::with_default(subscriber, || {
        global_handler_answer("POST", "/api/auth/logout", &error)
    });
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let log = std::fs::read_to_string(path).expect("captured uncaught error");
    assert!(log.contains("Unhandled exception in HTTP server"));
    assert!(
        !log.contains(MARKER),
        "the error log included PostgreSQL DETAIL"
    );
}

/// With a SQLSTATE the code alone decides, whatever the message says
/// (`src/gobby/storage/hub/postgres_pool.py:128-136`).
#[tokio::test]
async fn sqlstate_decides_before_the_message() {
    for code in [
        "08006", "40001", "40P01", "53300", "57P01", "57P02", "57P03", "57P05",
    ] {
        assert!(outage(server_error(code).await), "{code}");
    }
    for code in ["28P01", "42501", "42P01", "57014", "57P04"] {
        assert!(!outage(server_error(code).await), "{code}");
    }
}
