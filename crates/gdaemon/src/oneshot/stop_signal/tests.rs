//! The proof, the request and the signal, against a real loopback listener and a real
//! singleton record that this test process holds. The process table, the signal and the
//! handoff lock are scripted.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context;
use futures_util::future::BoxFuture;
use gobby_core::admission::ProcessStart;
use gobby_core::pid_file::{PidFileClaim, Role, claim_pid_file, read_checked_daemon};
use gobby_core::process_identity::ProcessInfo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, timeout};

use super::*;
use crate::admin_lifecycle::ports::{GuardRefusal, HandoffGuard, HeldLease, PortUnavailable};
use crate::front_door::peer_identity::AcceptedTuple;

#[path = "tests/late_accept.rs"]
mod late_accept;
#[path = "tests/no_listener.rs"]
mod no_listener;

const KEY: &str = "stop-signal-fixture-key";
const MACHINE: &str = "6f1c1f0e-4c4b-4f53-9d55-0a4f0f6b2c11";
const OTHER: u32 = u32::MAX - 1;
const GRACE: Duration = Duration::from_millis(75);
const EXIT_LIMIT: Duration = Duration::from_millis(250);
const TEST_LIMIT: Duration = Duration::from_secs(20);
const UNAVAILABLE: Answer = Answer(503, r#"{"status":"worker_unavailable"}"#);

type Events = Arc<Mutex<Vec<&'static str>>>;

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The HTTP status and body that the listener answers.
#[derive(Clone, Copy)]
struct Answer(u16, &'static str);

/// What one read of the process table reports.
#[derive(Clone, Copy)]
enum Owners {
    Own,
    Other,
    Two,
    Nobody,
    Unread,
}

struct Table {
    listener: SocketAddr,
    /// The first reads. Every later one reports this process.
    reads: Mutex<VecDeque<Owners>>,
}

impl ProcessTable for Table {
    fn socket_owners(&self, tuple: AcceptedTuple) -> Option<Vec<u32>> {
        assert_eq!(
            tuple.client, self.listener,
            "the server's end of the connection is asked about"
        );
        let own = std::process::id();
        match lock(&self.reads).pop_front().unwrap_or(Owners::Own) {
            Owners::Own => Some(vec![own]),
            Owners::Other => Some(vec![OTHER]),
            Owners::Two => Some(vec![own, OTHER]),
            Owners::Nobody => Some(Vec::new()),
            Owners::Unread => None,
        }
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

#[derive(Clone, Copy)]
enum Exit {
    AfterTerm,
    AfterKill,
    Never,
    /// Nothing can be read about the process after its SIGTERM.
    Unreadable,
}

struct Target {
    exit: Exit,
    events: Events,
}

impl TargetProcess for Target {
    fn signal(&self, pid: u32, kill: bool, verify: &dyn Fn() -> bool) -> bool {
        assert_eq!(pid, std::process::id());
        if !verify() {
            return false;
        }
        lock(&self.events).push(if kill { "kill" } else { "term" });
        true
    }

    fn presence(&self, _identity: &CheckedDaemonIdentity) -> ProcessPresence {
        let mut events = lock(&self.events);
        let exited = match self.exit {
            Exit::AfterTerm => events.contains(&"term"),
            Exit::AfterKill => events.contains(&"kill"),
            Exit::Never => false,
            Exit::Unreadable => return ProcessPresence::Unknown,
        };
        if !exited {
            return ProcessPresence::Same;
        }
        if !events.contains(&"exit") {
            events.push("exit");
        }
        ProcessPresence::Gone
    }
}

#[derive(Clone, Copy)]
enum Guard {
    Free,
    /// Taken, and gone when it is looked at again.
    Lost,
    Blocked,
    Unavailable,
}

struct Lease {
    lost: bool,
    events: Events,
}

impl HeldLease for Lease {
    fn still_held(&mut self) -> BoxFuture<'_, bool> {
        let held = !self.lost;
        Box::pin(async move { held })
    }

    fn release(
        self: Box<Self>,
        _deadline: Instant,
    ) -> BoxFuture<'static, Result<(), PortUnavailable>> {
        lock(&self.events).push("release");
        Box::pin(async { Ok(()) })
    }
}

struct Guards {
    script: Guard,
    events: Events,
}

impl HandoffGuardPort for Guards {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        assert_eq!(machine_id, MACHINE);
        let result = match self.script {
            Guard::Blocked => Err(GuardRefusal::Blocked("fixture handoff".into())),
            Guard::Unavailable => Err(GuardRefusal::Unavailable),
            script @ (Guard::Free | Guard::Lost) => {
                lock(&self.events).push("guard");
                Ok(HandoffGuard::new(Box::new(Lease {
                    lost: matches!(script, Guard::Lost),
                    events: self.events.clone(),
                })))
            }
        };
        Box::pin(async move { result })
    }
}

struct Marker {
    written: bool,
    events: Events,
}

impl StopMarker for Marker {
    fn publish(&self, restart: bool) -> bool {
        lock(&self.events).push(match (self.written, restart) {
            (true, true) => "restart_marker",
            (true, false) => "marker",
            (false, _) => "marker_failed",
        });
        self.written
    }
}

/// When another start takes the singleton.
#[derive(Clone, Copy, PartialEq)]
enum Successor {
    No,
    BeforeTheConnection,
    BeforeTheAnswer,
}

#[derive(Clone, Copy)]
struct Scenario {
    credential: &'static str,
    force: bool,
    answer: Answer,
    closes: bool,
    owners: &'static [Owners],
    /// Asks the real process table, which leaves `owners` unread.
    system_table: bool,
    successor: Successor,
    guard: Guard,
    exit: Exit,
    restart: bool,
    marker_written: bool,
}

const REFUSING_DAEMON: Scenario = Scenario {
    credential: KEY,
    restart: false,
    marker_written: true,
    force: false,
    answer: UNAVAILABLE,
    closes: false,
    owners: &[],
    system_table: false,
    successor: Successor::No,
    guard: Guard::Free,
    exit: Exit::AfterTerm,
};

struct Seen {
    outcome: Outcome,
    /// Every byte that the listener received.
    request: String,
    connections: usize,
    events: Vec<&'static str>,
    identity: CheckedDaemonIdentity,
}

/// The singleton of one fixture home, held by this process.
struct Singleton {
    home: tempfile::TempDir,
    claim: Mutex<Option<PidFileClaim>>,
}

impl Singleton {
    fn new() -> anyhow::Result<Self> {
        let singleton = Self {
            home: tempfile::tempdir()?,
            claim: Mutex::new(None),
        };
        singleton.start()?;
        Ok(singleton)
    }

    fn pid_file(&self) -> std::path::PathBuf {
        self.home.path().join("gobby.pid")
    }

    /// Ends the current generation and starts the next one.
    fn start(&self) -> anyhow::Result<()> {
        let mut held = lock(&self.claim);
        drop(held.take());
        *held =
            Some(claim_pid_file(&self.pid_file(), Role::Daemon)?.context("fixture claim refused")?);
        Ok(())
    }

    fn identity(&self) -> anyhow::Result<CheckedDaemonIdentity> {
        read_checked_daemon(&self.pid_file())?.context("fixture identity not proven")
    }
}

/// Answers one request on each connection, and notes every byte that arrives.
async fn serve(
    listener: &TcpListener,
    scenario: Scenario,
    singleton: &Singleton,
    received: &Mutex<(usize, Vec<u8>)>,
) -> anyhow::Result<()> {
    let mut open = Vec::new();
    loop {
        let (mut socket, _) = listener.accept().await?;
        lock(received).0 += 1;
        if !read_head(&mut socket, received).await? {
            continue;
        }
        if scenario.successor == Successor::BeforeTheAnswer {
            singleton.start()?;
        }
        let Answer(status, body) = scenario.answer;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        if !scenario.closes {
            open.push(socket);
        }
    }
}

/// Whether a whole request head arrived before the end of the stream.
async fn read_head(
    socket: &mut TcpStream,
    received: &Mutex<(usize, Vec<u8>)>,
) -> anyhow::Result<bool> {
    let mut buffer = [0; 1024];
    loop {
        let count = socket.read(&mut buffer).await?;
        if count == 0 {
            return Ok(false);
        }
        let mut received = lock(received);
        received.1.extend_from_slice(&buffer[..count]);
        if received.1.ends_with(b"\r\n\r\n") {
            return Ok(true);
        }
    }
}

async fn attempt(scenario: Scenario) -> anyhow::Result<Seen> {
    let singleton = Singleton::new()?;
    let identity = singleton.identity()?;
    if scenario.successor == Successor::BeforeTheConnection {
        singleton.start()?;
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let events = Events::default();
    let table = Table {
        listener: address,
        reads: Mutex::new(scenario.owners.iter().copied().collect()),
    };
    let guard = Guards {
        script: scenario.guard,
        events: events.clone(),
    };
    let process = Target {
        exit: scenario.exit,
        events: events.clone(),
    };
    let pid_file = singleton.pid_file();
    let request = Request {
        address,
        credential: scenario.credential,
        pid_file: &pid_file,
        machine: MACHINE,
        identity: &identity,
        force: scenario.force,
        restart: scenario.restart,
    };
    let marker = Marker {
        written: scenario.marker_written,
        events: events.clone(),
    };
    let ports = Ports {
        table: if scenario.system_table {
            &SystemTable
        } else {
            &table
        },
        guard: &guard,
        process: &process,
        marker: &marker,
        exit_limit: EXIT_LIMIT,
    };

    let received = Mutex::new((0, Vec::new()));
    let mut server = std::pin::pin!(serve(&listener, scenario, &singleton, &received));
    let outcome = tokio::select! {
        biased;
        outcome = timeout(TEST_LIMIT, stop(&request, &ports)) => outcome?,
        ended = &mut server => anyhow::bail!("the fixture listener ended: {ended:?}"),
    };
    // Bytes that were sent just before the attempt ended still count.
    if let Ok(ended) = timeout(GRACE, server).await {
        anyhow::bail!("the fixture listener ended: {ended:?}");
    }

    let (connections, bytes) = std::mem::take(&mut *lock(&received));
    let events = lock(&events).clone();
    Ok(Seen {
        outcome,
        request: String::from_utf8(bytes)?,
        connections,
        events,
        identity,
    })
}

fn header<'a>(request: &'a str, name: &str) -> Vec<&'a str> {
    request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
        .collect()
}

fn refused(reason: &'static str) -> Outcome {
    Outcome::Refused { reason }
}

#[tokio::test]
async fn the_proven_daemon_gets_one_sigterm() -> anyhow::Result<()> {
    for (force, events) in [
        (false, vec!["guard", "marker", "term", "exit", "release"]),
        (true, vec!["marker", "term", "exit"]),
    ] {
        for answer in [UNAVAILABLE, Answer(503, "not json")] {
            let seen = attempt(Scenario {
                force,
                answer,
                ..REFUSING_DAEMON
            })
            .await?;
            assert_eq!(seen.outcome, Outcome::Signalled);
            assert_eq!(seen.events, events, "force={force}");
            assert_eq!(seen.connections, 1);
            assert_eq!(
                seen.request.lines().next(),
                Some(
                    format!(
                        "POST /api/admin/shutdown/checked?force={force}&terminals=false HTTP/1.1"
                    )
                    .as_str()
                )
            );
            assert_eq!(
                header(&seen.request, "authorization"),
                [format!("Bearer {KEY}")]
            );
            let sent = header(&seen.request, "x-gobby-stop-identity");
            assert_eq!(sent.len(), 1);
            assert_eq!(
                serde_json::from_str::<CheckedDaemonIdentity>(sent[0])?,
                seen.identity
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_unproven_listener_gets_no_credential_and_no_signal() -> anyhow::Result<()> {
    use Owners::{Other, Own, Two, Unread};
    const PROVEN: &[Owners] = &[];
    let cases: [(&'static [Owners], Successor, Outcome); 6] = [
        (&[Other], Successor::No, refused("owner_mismatch")),
        (&[Own, Other], Successor::No, refused("owner_mismatch")),
        (&[Two], Successor::No, refused("several_owners")),
        // A platform without a reader answers the same way.
        (
            &[Unread, Unread, Unread, Unread],
            Successor::No,
            refused("incomplete_scan"),
        ),
        (
            &[Own, Unread, Unread, Unread],
            Successor::No,
            refused("incomplete_scan"),
        ),
        (
            PROVEN,
            Successor::BeforeTheConnection,
            Outcome::IdentityChanged,
        ),
    ];
    for (index, (owners, successor, expected)) in cases.into_iter().enumerate() {
        for force in [false, true] {
            let seen = attempt(Scenario {
                force,
                owners,
                successor,
                ..REFUSING_DAEMON
            })
            .await?;
            assert_eq!(seen.outcome, expected, "case {index}, force={force}");
            assert_eq!(seen.request, "", "case {index}, force={force}");
            assert_eq!(seen.events, [""; 0], "case {index}, force={force}");
            assert_eq!(seen.connections, 1, "case {index}, force={force}");
        }
    }
    // Without an operator key, a proven listener gets nothing either.
    for force in [false, true] {
        let seen = attempt(Scenario {
            force,
            credential: "",
            ..REFUSING_DAEMON
        })
        .await?;
        assert_eq!(
            seen.outcome,
            refused("credential_unavailable"),
            "force={force}"
        );
        assert_eq!(seen.request, "", "force={force}");
        assert_eq!(seen.events, [""; 0], "force={force}");
    }
    Ok(())
}

#[tokio::test]
async fn a_change_after_the_request_holds_the_signal() -> anyhow::Result<()> {
    use Owners::{Nobody, Other, Own, Two, Unread};
    let changed = [
        (
            Scenario {
                owners: &[Own, Own, Other],
                ..REFUSING_DAEMON
            },
            refused("owner_mismatch"),
        ),
        (
            Scenario {
                owners: &[Own, Own, Two],
                ..REFUSING_DAEMON
            },
            refused("several_owners"),
        ),
        (
            Scenario {
                owners: &[Own, Own, Own, Nobody],
                ..REFUSING_DAEMON
            },
            refused("no_owner"),
        ),
        (
            Scenario {
                owners: &[Own, Own, Unread, Unread, Unread, Unread],
                ..REFUSING_DAEMON
            },
            refused("incomplete_scan"),
        ),
        (
            Scenario {
                successor: Successor::BeforeTheAnswer,
                ..REFUSING_DAEMON
            },
            Outcome::IdentityChanged,
        ),
        (
            Scenario {
                closes: true,
                ..REFUSING_DAEMON
            },
            refused("connection_closed"),
        ),
    ];
    for (index, (scenario, expected)) in changed.into_iter().enumerate() {
        for force in [false, true] {
            let seen = attempt(Scenario { force, ..scenario }).await?;
            assert_eq!(seen.outcome, expected, "case {index}, force={force}");
            assert!(
                seen.request.starts_with("POST "),
                "case {index}, force={force}: the first proof passed"
            );
            assert!(
                !seen
                    .events
                    .iter()
                    .any(|event| matches!(*event, "term" | "kill")),
                "case {index}, force={force}: {:?}",
                seen.events
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn an_answer_other_than_an_unavailable_daemon_is_no_reason_to_signal() -> anyhow::Result<()> {
    let answers = [
        (
            Answer(200, r#"{"status":"shutting_down"}"#),
            Outcome::ShuttingDown,
        ),
        (
            Answer(409, r#"{"status":"handoff_pending"}"#),
            Outcome::HandoffPending,
        ),
        (
            Answer(409, r#"{"status":"stop_identity_mismatch"}"#),
            Outcome::IdentityChanged,
        ),
        (
            Answer(
                503,
                r#"{"error":"Daemon is shutting down","code":"shutdown_in_progress"}"#,
            ),
            Outcome::StopInProgress,
        ),
        (Answer(200, "{}"), refused("unexpected_answer")),
        (Answer(401, "{}"), refused("unexpected_answer")),
        (Answer(409, "{}"), refused("unexpected_answer")),
        (Answer(500, "{}"), refused("unexpected_answer")),
    ];
    for (answer, expected) in answers {
        for force in [false, true] {
            let seen = attempt(Scenario {
                force,
                answer,
                ..REFUSING_DAEMON
            })
            .await?;
            let Answer(status, body) = answer;
            assert_eq!(seen.outcome, expected, "{status} {body}, force={force}");
            assert_eq!(seen.events, [""; 0], "{status} {body}, force={force}");
            assert_eq!(seen.connections, 1, "{status} {body}, force={force}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_pending_handoff_or_an_unread_lock_holds_the_signal() -> anyhow::Result<()> {
    for (guard, expected) in [
        (Guard::Blocked, Outcome::HandoffPending),
        (Guard::Unavailable, refused("guard_unavailable")),
    ] {
        let held = attempt(Scenario {
            guard,
            ..REFUSING_DAEMON
        })
        .await?;
        assert_eq!(held.outcome, expected);
        assert_eq!(held.events, [""; 0]);

        let forced = attempt(Scenario {
            guard,
            force: true,
            ..REFUSING_DAEMON
        })
        .await?;
        assert_eq!(forced.outcome, Outcome::Signalled);
        assert_eq!(forced.events, ["marker", "term", "exit"]);
    }
    Ok(())
}

#[tokio::test]
async fn a_daemon_that_outlives_the_limit_gets_one_sigkill() -> anyhow::Result<()> {
    for (force, exit, outcome, events) in [
        (
            false,
            Exit::AfterKill,
            Outcome::Killed,
            vec!["guard", "marker", "term", "kill", "exit", "release"],
        ),
        (
            true,
            Exit::AfterKill,
            Outcome::Killed,
            vec!["marker", "term", "kill", "exit"],
        ),
        (
            true,
            Exit::Never,
            Outcome::Incomplete,
            vec!["marker", "term", "kill"],
        ),
    ] {
        let started = Instant::now();
        let seen = attempt(Scenario {
            force,
            exit,
            ..REFUSING_DAEMON
        })
        .await?;
        assert_eq!(seen.outcome, outcome);
        assert_eq!(seen.events, events);
        assert!(started.elapsed() >= EXIT_LIMIT, "the limit ran out first");
    }
    Ok(())
}

#[tokio::test]
async fn a_doubt_after_the_limit_holds_the_second_signal() -> anyhow::Result<()> {
    for (force, guard, exit) in [
        (false, Guard::Free, Exit::Unreadable),
        (true, Guard::Free, Exit::Unreadable),
        (false, Guard::Lost, Exit::Never),
    ] {
        let seen = attempt(Scenario {
            force,
            guard,
            exit,
            ..REFUSING_DAEMON
        })
        .await?;
        assert_eq!(seen.outcome, Outcome::Incomplete);
        assert!(seen.events.contains(&"term"), "{:?}", seen.events);
        assert!(!seen.events.contains(&"kill"), "{:?}", seen.events);
    }
    Ok(())
}

#[tokio::test]
async fn an_address_outside_loopback_is_never_dialled() -> anyhow::Result<()> {
    let singleton = Singleton::new()?;
    let identity = singleton.identity()?;
    let events = Events::default();
    let address = SocketAddr::from(([192, 0, 2, 1], 9));
    let outcome = timeout(
        TEST_LIMIT,
        stop(
            &Request {
                address,
                credential: KEY,
                pid_file: &singleton.pid_file(),
                machine: MACHINE,
                identity: &identity,
                force: true,
                restart: true,
            },
            &Ports {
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
                marker: &Marker {
                    written: true,
                    events: events.clone(),
                },
                exit_limit: EXIT_LIMIT,
            },
        ),
    )
    .await?;
    assert_eq!(outcome, refused("not_loopback"));
    assert_eq!(*lock(&events), [""; 0]);
    Ok(())
}

#[tokio::test]
async fn a_restart_is_asked_for_and_recorded_before_the_signal() -> anyhow::Result<()> {
    for (force, marker_written, events) in [
        (
            false,
            true,
            vec!["guard", "restart_marker", "term", "exit", "release"],
        ),
        (true, true, vec!["restart_marker", "term", "exit"]),
        // The stop goes on without the record.
        (true, false, vec!["marker_failed", "term", "exit"]),
    ] {
        let seen = attempt(Scenario {
            force,
            marker_written,
            restart: true,
            ..REFUSING_DAEMON
        })
        .await?;
        assert_eq!(seen.outcome, Outcome::Signalled);
        assert_eq!(seen.events, events, "force={force}");
        assert_eq!(
            seen.request.lines().next(),
            Some(
                format!(
                    "POST /api/admin/shutdown/checked?force={force}&terminals=false\
                     &restart_supervisor=true HTTP/1.1"
                )
                .as_str()
            )
        );
    }
    Ok(())
}

#[tokio::test]
async fn only_a_signal_refused_at_the_last_proof_leaves_a_record() -> anyhow::Result<()> {
    use Owners::{Nobody, Other, Own};
    let restart = Scenario {
        force: true,
        restart: true,
        ..REFUSING_DAEMON
    };
    // Each proof reads the table twice. The third proof belongs to the signal itself.
    let changed_before_the_signal = Scenario {
        owners: &[Own, Own, Own, Own, Other],
        ..restart
    };
    for (index, (scenario, expected, events)) in [
        (
            changed_before_the_signal,
            refused("owner_mismatch"),
            vec!["restart_marker"],
        ),
        (
            Scenario {
                restart: false,
                ..changed_before_the_signal
            },
            refused("owner_mismatch"),
            vec!["marker"],
        ),
        (
            Scenario {
                owners: &[Own, Own, Nobody],
                ..restart
            },
            refused("no_owner"),
            vec![],
        ),
        (
            Scenario {
                successor: Successor::BeforeTheAnswer,
                ..restart
            },
            Outcome::IdentityChanged,
            vec![],
        ),
        (
            Scenario {
                force: false,
                guard: Guard::Blocked,
                ..restart
            },
            Outcome::HandoffPending,
            vec![],
        ),
        (
            Scenario {
                force: false,
                guard: Guard::Unavailable,
                ..restart
            },
            refused("guard_unavailable"),
            vec![],
        ),
        (
            Scenario {
                answer: Answer(200, r#"{"status":"shutting_down"}"#),
                ..restart
            },
            Outcome::ShuttingDown,
            vec![],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let seen = attempt(scenario).await?;
        assert_eq!(seen.outcome, expected, "case {index}");
        assert_eq!(seen.events, events, "case {index}");
    }
    Ok(())
}

#[test]
fn the_home_marker_records_the_stop_or_the_restart() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let paths =
        ["shutdown_source.json", "shutdown_intent_active.json"].map(|name| home.path().join(name));
    let marker = HomeMarker(home.path());

    for (restart, source, intent, scope) in [
        (false, "cli_stop", "stop", Value::Null),
        (true, "cli_restart", "restart", "supervisor".into()),
    ] {
        assert!(marker.publish(restart), "{source} is written");
        for path in &paths {
            let record: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            assert_eq!(record["source"], source);
            assert_eq!(record["intent"], intent);
            assert_eq!(record["sender_pid"], std::process::id());
            assert_eq!(record["details"]["restart_scope"], scope);
        }
    }
    Ok(())
}
