//! A connection lost while the hub step verifies the schema (ruling W5). A forwarder in front
//! of the isolated test hub drops both sockets when the client sends a chosen statement, so the
//! verify fails with a real driver error, and the hub step must class it by that driver cause.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::schema::{SchemaIdentityContract, SchemaRunner};
use gobby_test_support::hub_guard::{DbUrlError, database_url_with_env};
use postgres::config::Host;

use super::CountingPgConnector;
use crate::startup::hub::{
    ConnectError, HubOutcome, STARTUP_RETRY_DELAYS, VerifyRefusal, connect_with_retry,
    verify_database_identity, verify_disposition,
};

/// The statement verify sends first after the head check: its receipts read.
const RECEIPTS_READ: &[u8] = b"SELECT version, filename, checksum FROM";

/// The statement the head check sends first.
const HEAD_READ: &[u8] = b"SELECT tablename FROM pg_tables";

/// The test hub from `DATABASE_URL`, or `None` after printing a skip line.
#[allow(clippy::print_stderr)]
fn test_database_url() -> Option<String> {
    match database_url_with_env(&|name| std::env::var(name).ok()) {
        Ok(url) => Some(url),
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

/// Forwards each accepted connection to the hub and cuts the first `limit` connections whose
/// client bytes carry `trigger`, before that statement reaches the hub.
struct CuttingForwarder {
    address: SocketAddr,
    cuts: Arc<AtomicUsize>,
}

impl CuttingForwarder {
    fn start(upstream: SocketAddr, trigger: &'static [u8], limit: usize) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let cuts = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&cuts);
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let Ok(server) = TcpStream::connect(upstream) else {
                    let _ = client.shutdown(Shutdown::Both);
                    continue;
                };
                let counted = Arc::clone(&counted);
                std::thread::spawn(move || forward(client, server, trigger, limit, &counted));
            }
        });
        Ok(Self { address, cuts })
    }

    fn cuts(&self) -> usize {
        self.cuts.load(Ordering::SeqCst)
    }
}

/// Copies hub bytes to the client on a second thread and client bytes to the hub here, until
/// either side closes or the trigger is seen while cuts remain.
fn forward(client: TcpStream, server: TcpStream, trigger: &[u8], limit: usize, cuts: &AtomicUsize) {
    let (Ok(mut from_server), Ok(mut to_client)) = (server.try_clone(), client.try_clone()) else {
        return;
    };
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_server, &mut to_client);
        let _ = to_client.shutdown(Shutdown::Both);
    });
    let (mut from_client, mut to_server) = (client, server);
    let mut seen: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = match from_client.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        seen.extend_from_slice(&chunk[..read]);
        if seen.windows(trigger.len()).any(|window| window == trigger)
            && cuts
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |done| {
                    (done < limit).then_some(done + 1)
                })
                .is_ok()
        {
            let _ = from_client.shutdown(Shutdown::Both);
            let _ = to_server.shutdown(Shutdown::Both);
            return;
        }
        let keep = seen.len().saturating_sub(trigger.len());
        seen.drain(..keep);
        if to_server.write_all(&chunk[..read]).is_err() {
            break;
        }
    }
    let _ = to_server.shutdown(Shutdown::Both);
}

/// A scratch schema on the test hub whose `schema_migrations` holds one receipt at the embedded
/// head, so the head check passes and verify goes on to read the receipts. No schema is
/// applied. It is dropped with the fixture.
struct ScratchHead {
    admin: postgres::Client,
    config: postgres::Config,
    schema: String,
}

impl ScratchHead {
    fn create(database_url: &str) -> Result<Self> {
        let config: postgres::Config = database_url.parse()?;
        anyhow::ensure!(
            config.get_dbname().unwrap_or_default().ends_with("_test"),
            "these tests require an isolated *_test database"
        );
        let mut admin = config.connect(postgres::NoTls)?;
        let schema = format!("gobby_test_verify_loss_{}", uuid::Uuid::new_v4().simple());
        let head = SchemaIdentityContract::embedded().latest_version;
        admin.batch_execute(&format!(
            "CREATE SCHEMA {schema}; \
             CREATE TABLE {schema}.schema_migrations (version integer PRIMARY KEY, \
             filename text NOT NULL, checksum text NOT NULL); \
             INSERT INTO {schema}.schema_migrations VALUES ({head}, 'scratch.sql', 'scratch');"
        ))?;
        Ok(Self {
            admin,
            config,
            schema,
        })
    }

    /// The hub's own address, which the forwarder dials.
    fn upstream(&self) -> Result<SocketAddr> {
        let host = match self.config.get_hosts().first() {
            Some(Host::Tcp(host)) => host.clone(),
            other => anyhow::bail!("the test hub is not a TCP host: {other:?}"),
        };
        let port = self.config.get_ports().first().copied().unwrap_or(5432);
        (host.as_str(), port)
            .to_socket_addrs()?
            .next()
            .context("the test hub host resolves to no address")
    }

    /// A plain-text URL through `forwarder` whose current schema is the scratch schema.
    fn url_through(&self, forwarder: &CuttingForwarder) -> Result<String> {
        let plain = |value: &str| {
            value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        };
        let user = self.config.get_user().unwrap_or_default();
        let password = std::str::from_utf8(self.config.get_password().unwrap_or_default())?;
        let dbname = self.config.get_dbname().unwrap_or_default();
        anyhow::ensure!(
            [user, password, dbname].into_iter().all(plain),
            "the test hub URL needs no percent-encoding"
        );
        Ok(format!(
            "postgresql://{user}:{password}@{}/{dbname}?sslmode=disable&connect_timeout=5\
             &options=-c%20search_path%3D{}",
            forwarder.address, self.schema
        ))
    }
}

impl Drop for ScratchHead {
    fn drop(&mut self) {
        let _ = self
            .admin
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema));
    }
}

/// Verifies the scratch schema through a forwarder that cuts on `trigger`: the error, and how
/// many connections the forwarder cut.
fn verify_with_loss_at(
    database_url: &str,
    trigger: &'static [u8],
) -> Result<(anyhow::Error, usize)> {
    let scratch = ScratchHead::create(database_url)?;
    let forwarder = CuttingForwarder::start(scratch.upstream()?, trigger, 1)?;
    let mut client = connect_readwrite_without_grant(&scratch.url_through(&forwarder)?)?;
    let mut runner = SchemaRunner::new(&mut client, scratch.schema.clone())?;
    let error = match verify_database_identity(&mut runner, false) {
        Ok(report) => anyhow::bail!("verify succeeded through a cut connection: {report:?}"),
        Err(error) => error,
    };
    Ok((error, forwarder.cuts()))
}

/// Asserts the setup lost the connection and verify did not refuse, then that the hub step
/// classes the error as an unavailable hub.
fn assert_transient(error: &anyhow::Error, cuts: usize) {
    assert_eq!(cuts, 1, "the forwarder cut the connection once: {error:#}");
    assert!(
        error.downcast_ref::<VerifyRefusal>().is_none(),
        "a lost connection is not a verify refusal: {error:#}"
    );
    let disposition = verify_disposition(error);
    assert!(
        matches!(disposition, ConnectError::Transient(_)),
        "a connection lost during verify is an unavailable hub, retried: got {disposition:?} \
         for {error:#}"
    );
}

#[test]
fn a_connection_lost_while_verify_reads_the_receipts_is_transient() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let (error, cuts) = verify_with_loss_at(&database_url, RECEIPTS_READ)?;
    assert_transient(&error, cuts);
    Ok(())
}

#[test]
fn a_connection_lost_while_verify_reads_the_head_is_transient() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let (error, cuts) = verify_with_loss_at(&database_url, HEAD_READ)?;
    assert_transient(&error, cuts);
    Ok(())
}

/// The production connector, through a forwarder that cuts only its first verify: the hub step
/// retries, and the second attempt reaches verify and refuses the scratch receipts as drift.
#[test]
fn the_hub_step_retries_a_connection_lost_mid_verify() -> Result<()> {
    let Some(database_url) = test_database_url() else {
        return Ok(());
    };
    let scratch = ScratchHead::create(&database_url)?;
    let forwarder = CuttingForwarder::start(scratch.upstream()?, RECEIPTS_READ, 1)?;
    let connector = CountingPgConnector::for_url(&scratch.url_through(&forwarder)?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()?;

    let outcome = runtime.block_on(connect_with_retry(
        Arc::clone(&connector),
        &STARTUP_RETRY_DELAYS,
    ));
    let ended = match outcome {
        HubOutcome::Exit(error) => format!("Exit: {error:#}"),
        HubOutcome::Refused(refusal) => format!("Refused: {}", refusal.public_reason()),
        HubOutcome::Ready(_) => "Ready".to_owned(),
    };

    assert_eq!(
        forwarder.cuts(),
        1,
        "the first verify lost its connection: {ended}"
    );
    assert_eq!(
        (connector.attempts(), ended.as_str()),
        (2, format!("Refused: {}", super::VERIFY_REFUSED).as_str()),
        "the lost verify is retried, and the retry refuses the scratch receipts"
    );
    Ok(())
}
