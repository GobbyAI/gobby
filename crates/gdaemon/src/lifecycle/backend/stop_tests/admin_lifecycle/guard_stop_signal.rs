//! The signal fallback of the stop verb with the real handoff lock.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::admission::ProcessStart;
use gobby_core::pid_file::{
    CheckedDaemonIdentity, ProcessPresence, Role, claim_pid_file, read_checked_daemon,
};
use gobby_core::process_identity::ProcessInfo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};

use super::{APPLICATION, MACHINE, PgHandoffGuard, pool, run_database, staging_admitted};
use crate::front_door::peer_identity::{AcceptedTuple, ProcessTable};
use crate::oneshot::stop_signal::{HomeMarker, Outcome, Ports, Request, TargetProcess, stop};

/// This process owns every connection.
struct OwnTable;

impl ProcessTable for OwnTable {
    fn socket_owners(&self, _tuple: AcceptedTuple) -> Option<Vec<u32>> {
        Some(vec![std::process::id()])
    }

    fn start(&self, _pid: u32) -> Option<ProcessStart> {
        None
    }

    fn info(&self, _pid: u32) -> Option<ProcessInfo> {
        None
    }

    fn real_uid(&self, _pid: u32) -> Option<u32> {
        None
    }

    fn own_uid(&self) -> u32 {
        0
    }

    fn effective_uid(&self, _pid: u32) -> Option<u32> {
        None
    }

    fn own_euid(&self) -> u32 {
        0
    }
}

/// Outlives its SIGTERM and exits on SIGKILL. No real signal is sent.
#[derive(Default)]
struct Stubborn {
    terminated: AtomicBool,
    killed: AtomicBool,
}

impl TargetProcess for Stubborn {
    fn signal(&self, _pid: u32, kill: bool, verify: &dyn Fn() -> bool) -> bool {
        if !verify() {
            return false;
        }
        let signal = if kill { &self.killed } else { &self.terminated };
        signal.store(true, Ordering::SeqCst);
        true
    }

    fn presence(&self, _identity: &CheckedDaemonIdentity) -> ProcessPresence {
        if self.killed.load(Ordering::SeqCst) {
            ProcessPresence::Gone
        } else {
            ProcessPresence::Same
        }
    }
}

/// Answers the one request with 503, and looks at the lock while the process is stopping.
async fn refuse_and_observe(
    listener: &TcpListener,
    process: &Stubborn,
    probe: &gobby_core::postgres_pool::Pool,
    fenced: &AtomicBool,
) -> Result<()> {
    let (mut socket, _) = listener.accept().await?;
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(socket.read_u8().await?);
    }
    socket
        .write_all(b"HTTP/1.1 503 Fixture\r\nContent-Length: 2\r\n\r\n{}")
        .await?;
    while !process.terminated.load(Ordering::SeqCst) {
        sleep(Duration::from_millis(10)).await;
    }
    let admitted = staging_admitted(probe).await?;
    anyhow::ensure!(
        !process.killed.load(Ordering::SeqCst),
        "the lock was read too late"
    );
    fenced.store(!admitted, Ordering::SeqCst);
    std::future::pending().await
}

#[tokio::test]
async fn the_handoff_lock_is_held_through_both_signals() -> Result<()> {
    let Some(run) = run_database().await? else {
        return Ok(());
    };
    let probe = pool(run.url(), "gobby-gdaemon-stop-signal-probe")?;
    assert!(staging_admitted(&probe).await?, "staging starts unfenced");

    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let _claim = claim_pid_file(&pid_file, Role::Daemon)?.context("fixture claim refused")?;
    let identity = read_checked_daemon(&pid_file)?.context("fixture identity not proven")?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address: SocketAddr = listener.local_addr()?;
    let machine = MACHINE.to_string();
    let guard = PgHandoffGuard::new(pool(run.url(), APPLICATION)?);
    let process = Stubborn::default();
    let fenced = AtomicBool::new(false);

    let request = Request {
        address,
        credential: "stop-signal-fixture-key",
        pid_file: &pid_file,
        machine: &machine,
        identity: &identity,
        force: false,
        restart: false,
    };
    let ports = Ports {
        table: &OwnTable,
        guard: &guard,
        process: &process,
        marker: &HomeMarker(home.path()),
        exit_limit: Duration::from_secs(3),
    };
    let outcome = tokio::select! {
        biased;
        outcome = timeout(Duration::from_secs(30), stop(&request, &ports)) => outcome?,
        ended = refuse_and_observe(&listener, &process, &probe, &fenced) => {
            anyhow::bail!("the fixture listener ended: {ended:?}")
        }
    };

    assert_eq!(outcome, Outcome::Killed);
    assert!(
        fenced.load(Ordering::SeqCst),
        "staging was admitted between the two signals"
    );
    assert!(
        staging_admitted(&probe).await?,
        "the lock is free after the exit"
    );
    Ok(())
}
