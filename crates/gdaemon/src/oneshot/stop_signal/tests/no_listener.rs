//! A forced stop of a daemon that listens nowhere: the singleton record is its whole proof.

use tokio::net::TcpSocket;

use super::*;

/// What the singleton record says when the attempt starts.
#[derive(Clone, Copy, Debug)]
enum Record {
    Matching,
    OtherBirth,
    Replaced,
    Missing,
    Unreadable,
}

/// Keeps the port without listening on it. With `appears`, a listener takes it between the
/// first proof and the signal.
struct Port {
    marker: Marker,
    appears: bool,
    socket: Mutex<Option<TcpSocket>>,
    listener: Mutex<Option<TcpListener>>,
}

impl StopMarker for Port {
    fn publish(&self, restart: bool) -> bool {
        if self.appears {
            let socket = lock(&self.socket).take().expect("one marker per attempt");
            *lock(&self.listener) = Some(socket.listen(8).expect("listen on the kept port"));
        }
        self.marker.publish(restart)
    }
}

/// The outcome, the events, and every byte that a listener on the port received.
async fn attempt(
    force: bool,
    record: Record,
    appears: bool,
) -> anyhow::Result<(Outcome, Vec<&'static str>, Vec<u8>)> {
    let singleton = Singleton::new()?;
    let mut identity = singleton.identity()?;
    let pid_file = singleton.pid_file();
    match record {
        Record::Matching => {}
        Record::OtherBirth => identity.birth_time_bits ^= 1,
        Record::Replaced => singleton.start()?,
        Record::Missing => std::fs::remove_file(&pid_file)?,
        Record::Unreadable => std::fs::write(&pid_file, "not a record")?,
    }
    let socket = TcpSocket::new_v4()?;
    socket.bind((Ipv4Addr::LOCALHOST, 0).into())?;
    let address = socket.local_addr()?;
    let events = Events::default();
    let port = Port {
        marker: Marker {
            written: true,
            events: events.clone(),
        },
        appears,
        socket: Mutex::new(Some(socket)),
        listener: Mutex::new(None),
    };
    let request = Request {
        address,
        credential: KEY,
        pid_file: &pid_file,
        machine: MACHINE,
        identity: &identity,
        force,
        restart: false,
    };
    let ports = Ports {
        table: &Table {
            listener: address,
            reads: Mutex::default(),
        },
        guard: &Guards {
            script: Guard::Free,
            events: events.clone(),
        },
        process: &Target {
            exit: Exit::AfterTerm,
            events: events.clone(),
        },
        marker: &port,
        exit_limit: EXIT_LIMIT,
    };
    let outcome = timeout(TEST_LIMIT, stop(&request, &ports)).await?;

    let mut received = Vec::new();
    let listener = lock(&port.listener).take();
    if let Some(listener) = listener {
        while let Ok(accepted) = timeout(GRACE, listener.accept()).await {
            let (mut stream, _) = accepted?;
            timeout(TEST_LIMIT, stream.read_to_end(&mut received)).await??;
        }
    }
    let events = lock(&events).clone();
    Ok((outcome, events, received))
}

#[tokio::test]
async fn a_forced_stop_signals_the_recorded_daemon_without_a_listener() -> anyhow::Result<()> {
    let (outcome, events, _) = attempt(true, Record::Matching, false).await?;
    assert_eq!(outcome, Outcome::Signalled);
    assert_eq!(events, ["marker", "term", "exit"]);
    Ok(())
}

#[tokio::test]
async fn an_unforced_stop_needs_a_listener() -> anyhow::Result<()> {
    let (outcome, events, _) = attempt(false, Record::Matching, false).await?;
    assert_eq!(outcome, refused("connection_failed"));
    assert_eq!(events, [""; 0]);
    Ok(())
}

#[tokio::test]
async fn a_listener_that_appears_before_the_signal_holds_it() -> anyhow::Result<()> {
    let (outcome, events, received) = attempt(true, Record::Matching, true).await?;
    assert_eq!(outcome, refused("listener_appeared"));
    assert_eq!(events, ["marker"]);
    assert!(received.is_empty(), "the listener received a request");
    Ok(())
}

#[tokio::test]
async fn a_forced_stop_without_a_listener_needs_the_exact_record() -> anyhow::Result<()> {
    for record in [
        Record::OtherBirth,
        Record::Replaced,
        Record::Missing,
        Record::Unreadable,
    ] {
        let (outcome, events, _) = attempt(true, record, false).await?;
        assert_eq!(outcome, Outcome::IdentityChanged, "{record:?}");
        assert_eq!(events, [""; 0], "{record:?}");
    }
    Ok(())
}

#[test]
fn only_an_unreadable_bootstrap_file_refuses_for_its_key() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let bootstrap = home.path().join("bootstrap.yaml");
    assert_eq!(operator_key(&bootstrap).as_deref(), Some(""), "missing");
    for (contents, key) in [
        ("api_key: ' fixture-key '\n", Some("fixture-key")),
        ("daemon_port: 1\n", Some("")),
        ("api_key: null\n", Some("")),
        ("api_key: ' '\n", Some("")),
        ("", Some("")),
        ("not: [valid", None),
    ] {
        std::fs::write(&bootstrap, contents)?;
        assert_eq!(operator_key(&bootstrap).as_deref(), key, "{contents:?}");
    }
    std::fs::remove_file(&bootstrap)?;
    std::fs::create_dir(&bootstrap)?;
    assert_eq!(operator_key(&bootstrap), None, "unreadable");
    #[cfg(unix)]
    {
        std::fs::remove_dir(&bootstrap)?;
        std::os::unix::fs::symlink(home.path().join("absent"), &bootstrap)?;
        assert_eq!(operator_key(&bootstrap), None, "dangling link");
    }
    Ok(())
}
