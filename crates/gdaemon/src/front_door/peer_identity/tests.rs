use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Extensions, HeaderValue, Request};
use gobby_core::admission::{
    Admission, AgentClaims, Caller, Confinement, LauncherScope, PeerClaimant, PendingSocketPeer,
    ProcessStart, Refusal, SocketPeerProbe, VerifiedCredentialIssuer, VerifiedSocketPeer,
    verified_credential_issuer, verified_socket_peer,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::ProcessInfo;

use super::*;
use crate::front_door::auth::KeyIdentity;
use crate::front_door::browser_testing::{LocalAddress, ObservedPeer};
use crate::front_door::internal_call::VerifiedCredential;

const DAEMON: &str = "127.0.0.1:60887";
const MACHINE: &str = "6f1c1f0e-4c4b-4f53-9d55-0a4f0f6b2c11";

fn addr(text: &str) -> SocketAddr {
    text.parse().expect("a socket address")
}

fn tuple() -> AcceptedTuple {
    AcceptedTuple {
        client: addr("127.0.0.1:53111"),
        server: addr(DAEMON),
    }
}

/// A process table that answers each read from a script, in call order for the reads a
/// resolution repeats.
#[derive(Default)]
struct Scripted {
    owners: Mutex<VecDeque<Option<Vec<u32>>>>,
    /// How many socket-owner scans ran, and how long each one takes.
    scans: AtomicUsize,
    scan_time: Duration,
    starts: Mutex<HashMap<u32, VecDeque<Option<ProcessStart>>>>,
    infos: HashMap<u32, ProcessInfo>,
    /// The first answers of a pid's facts, given before the standing one in `infos`.
    early_infos: Mutex<HashMap<u32, VecDeque<Option<ProcessInfo>>>>,
    /// Every pid whose facts were read, in order.
    info_reads: Mutex<Vec<u32>>,
    uids: HashMap<u32, u32>,
    own_uid: u32,
    euids: HashMap<u32, u32>,
    own_euid: u32,
    /// Every pid whose effective user was read, in order.
    euid_reads: Mutex<Vec<u32>>,
}

impl Scripted {
    fn owners(self, answers: &[Option<&[u32]>]) -> Self {
        *self.owners.lock().unwrap() = answers.iter().map(|a| a.map(<[u32]>::to_vec)).collect();
        self
    }

    fn start(self, pid: u32, answers: &[Option<i64>]) -> Self {
        self.starts.lock().unwrap().insert(
            pid,
            answers
                .iter()
                .map(|a| a.map(ProcessStart::from_unix_micros))
                .collect(),
        );
        self
    }

    fn process(mut self, pid: u32, parent: Option<u32>, name: &str, argv: &[&str]) -> Self {
        let argv = Some(argv.iter().map(|arg| (*arg).to_owned()).collect());
        self.infos.insert(
            pid,
            ProcessInfo {
                parent,
                name: name.to_owned(),
                argv,
            },
        );
        self
    }

    fn uid(mut self, pid: u32, uid: u32) -> Self {
        self.uids.insert(pid, uid);
        self
    }
}

impl ProcessTable for Scripted {
    fn socket_owners(&self, observed: AcceptedTuple) -> Option<Vec<u32>> {
        assert_eq!(
            observed,
            tuple(),
            "the table is asked about the accepted tuple"
        );
        self.scans.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.scan_time);
        self.owners.lock().unwrap().pop_front().flatten()
    }

    fn start(&self, pid: u32) -> Option<ProcessStart> {
        let mut starts = self.starts.lock().unwrap();
        let answers = starts.get_mut(&pid)?;
        // The last scripted answer repeats.
        if answers.len() > 1 {
            answers.pop_front().flatten()
        } else {
            answers.front().copied().flatten()
        }
    }

    fn info(&self, pid: u32) -> Option<ProcessInfo> {
        self.info_reads.lock().unwrap().push(pid);
        let mut early = self.early_infos.lock().unwrap();
        match early.get_mut(&pid).and_then(VecDeque::pop_front) {
            Some(answer) => answer,
            None => self.infos.get(&pid).cloned(),
        }
    }

    fn real_uid(&self, pid: u32) -> Option<u32> {
        self.uids.get(&pid).copied()
    }

    fn own_uid(&self) -> u32 {
        self.own_uid
    }

    fn effective_uid(&self, pid: u32) -> Option<u32> {
        self.euid_reads.lock().unwrap().push(pid);
        self.euids.get(&pid).copied()
    }

    fn own_euid(&self) -> u32 {
        self.own_euid
    }
}

/// What a consumer that gates ownership on the fact would write: one ownership write per
/// proved peer, none without one.
fn ownership_writes(peer: Option<&VerifiedSocketPeer>) -> usize {
    usize::from(peer.is_some())
}

fn api_key_caller() -> Caller {
    Caller::ApiKey {
        user_id: "key-user".into(),
        machine_id: MACHINE.into(),
        key_id: "key-1".into(),
    }
}

fn claims(kind: &str) -> AgentClaims {
    AgentClaims {
        kind: kind.into(),
        session_id: "minted-session".into(),
        project_id: "project-1".into(),
        machine_id: MACHINE.into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }
}

fn bearer_credential() -> VerifiedCredential {
    VerifiedCredential::Bearer {
        authorization: HeaderValue::from_static("Bearer verified"),
        bound: Default::default(),
    }
}

fn api_key_credential() -> VerifiedCredential {
    VerifiedCredential::ApiKey(KeyIdentity {
        user_id: "key-user".into(),
        machine_id: MACHINE.into(),
        key_id: "key-1".into(),
    })
}

/// A pool whose every checkout fails: nothing listens on port 9.
fn failing_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://gobby_daemon_runtime@127.0.0.1:9/gobby",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-peer-identity-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool builds without connecting"),
    )
}

fn admitted(caller: Caller, credential: Option<VerifiedCredential>, peer: &str) -> Extensions {
    let mut extensions = Extensions::new();
    extensions.insert(Admission::Admitted(caller));
    if let Some(credential) = credential {
        extensions.insert(credential);
    }
    extensions.insert(ObservedPeer(addr(peer)));
    extensions.insert(LocalAddress(addr(DAEMON)));
    extensions
}

/// A request carrying `extensions` plus every wire selector a forged client could send for
/// these facts: the Python forwarding port, forwarded-for addresses, session, machine,
/// user and run ids, and a JSON body naming a process, a start time and an issuer. Every
/// door-path observation below passes this request through the fact producer and then the
/// accessors, so a producer or accessor that ever trusted one of them would change an
/// asserted fact.
fn spoofed_wire(extensions: Extensions) -> Request<String> {
    let body = serde_json::json!({
        "pid": 1,
        "parent_pid": 1,
        "start_time": 1,
        "peer_port": 53111,
        "session_id": "spoofed-session",
        "user_id": "spoofed-user",
        "issuer": {"minting_session": {"session_id": "spoofed-session"}},
    });
    let mut request = Request::new(body.to_string());
    for (name, value) in [
        ("x-gobby-peer-port", "53111"),
        ("x-forwarded-for", "127.0.0.1"),
        ("forwarded", "for=127.0.0.1"),
        ("x-real-ip", "127.0.0.1"),
        ("x-gobby-session-id", "spoofed-session"),
        ("x-gobby-machine-id", MACHINE),
        ("x-gobby-user-id", "spoofed-user"),
        ("x-gobby-agent-run-id", "spoofed-run"),
    ] {
        request
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    *request.extensions_mut() = extensions;
    request
}

/// The facts a consumer reads from a door-admitted request whose wire is forged: the
/// producer receives the whole forged request, headers and body, as the door hands it.
async fn facts(
    table: Arc<dyn ProcessTable>,
    pool: Option<Arc<Pool>>,
    extensions: Extensions,
) -> (
    Option<VerifiedSocketPeer>,
    Option<VerifiedCredentialIssuer>,
    Extensions,
) {
    // Admission's record proves a non-signed caller by the credential it verified; this
    // stands in for it, since these observations never run admission.
    let proof = extensions
        .get::<VerifiedCredential>()
        .map(|_| CallerProof::CREDENTIAL);
    let mut request = spoofed_wire(extensions);
    attach_facts(table, pool, &mut request, proof).await;
    let (parts, _forged_body) = request.into_parts();
    let peer = verified_socket_peer(&parts).await;
    let issuer = verified_credential_issuer(&parts).cloned();
    (peer, issuer, parts.extensions)
}

#[tokio::test]
async fn accepted_socket_identity_gates_ownership_before_any_write() {
    // Refusals first: each proves nothing, so the consumer writes nothing.
    for (label, peer, local) in [
        ("remote peer", "10.1.2.3:53111", DAEMON),
        (
            "remote daemon endpoint",
            "127.0.0.1:53111",
            "192.168.4.2:60887",
        ),
        ("mixed families", "[::1]:53111", DAEMON),
    ] {
        assert_eq!(local_tuple(addr(peer), addr(local)), None, "{label}");
    }
    let unreachable = Scripted::default();
    let (peer, _, _) = facts(
        Arc::new(unreachable),
        None,
        admitted(
            api_key_caller(),
            Some(api_key_credential()),
            "10.1.2.3:53111",
        ),
    )
    .await;
    assert_eq!(
        ownership_writes(peer.as_ref()),
        0,
        "a remote peer is never observed"
    );

    let mut no_socket = admitted(
        api_key_caller(),
        Some(api_key_credential()),
        "127.0.0.1:53111",
    );
    // Only the accepted socket names the peer: a request whose peer the door did not
    // observe has nothing to probe, whatever port its forged header and body claim.
    no_socket.remove::<ObservedPeer>();
    let (peer, _, _) = facts(Arc::new(Scripted::default()), None, no_socket).await;
    assert_eq!(peer, None, "no observed peer, no fact");

    let refusals: [(&str, Scripted); 6] = [
        // The platform leg with no socket reader answers nothing to every read.
        ("no socket reader on this platform", Scripted::default()),
        (
            "ambiguous owners",
            Scripted::default()
                .owners(&[Some(&[11, 12])])
                .start(11, &[Some(1)])
                .start(12, &[Some(2)]),
        ),
        ("unreadable table", Scripted::default().owners(&[None])),
        (
            "no start identity",
            Scripted::default()
                .owners(&[Some(&[11]), Some(&[11])])
                .start(11, &[None]),
        ),
        (
            "pid reused between reads",
            Scripted::default()
                .owners(&[Some(&[11]), Some(&[11])])
                .start(11, &[Some(100), Some(200)]),
        ),
        (
            "socket vanished on the second look",
            Scripted::default()
                .owners(&[Some(&[11]), Some(&[])])
                .start(11, &[Some(100)]),
        ),
    ];
    for (label, table) in refusals {
        let peer = resolve(&table, tuple());
        assert_eq!(peer, None, "{label}");
        assert_eq!(ownership_writes(peer.as_ref()), 0, "{label}");
    }

    // A loopback pair in one family is observed; a mapped IPv4 address is canonical.
    assert_eq!(
        local_tuple(addr("127.0.0.1:53111"), addr(DAEMON)),
        Some(tuple()),
        "loopback IPv4"
    );
    assert_eq!(
        local_tuple(addr("[::ffff:127.0.0.1]:53111"), addr(DAEMON)),
        Some(tuple()),
        "mapped IPv4 is canonicalized"
    );

    // One stable owner with a CLI parent proves the peer and its claimant.
    let cli = || {
        Scripted::default()
            .owners(&[Some(&[4242]), Some(&[4242])])
            .start(4242, &[Some(1_000)])
            .start(4000, &[Some(900)])
            .process(4242, Some(4000), "hook-client", &["hook-client"])
            .process(4000, Some(1), "agent-cli", &["agent-cli"])
    };
    let proved = resolve(&cli(), tuple());
    assert_eq!(
        proved,
        Some(VerifiedSocketPeer::new(
            4242,
            ProcessStart::from_unix_micros(1_000),
            Some(PeerClaimant::Cli {
                parent_pid: 4000,
                cli_pid: 4000,
                start: ProcessStart::from_unix_micros(900),
            }),
        )),
        "a stable live owner and its CLI"
    );
    assert_eq!(ownership_writes(proved.as_ref()), 1);

    // Through the door the accepted socket alone selects that peer: the forged wire
    // names other processes, ports and sessions, and changes nothing.
    let (door, _, _) = facts(
        Arc::new(cli()),
        None,
        admitted(
            api_key_caller(),
            Some(api_key_credential()),
            "127.0.0.1:53111",
        ),
    )
    .await;
    assert_eq!(door, proved, "the door proves the socket's owner");

    // A shared host proves the seat only when it runs as this daemon's user.
    let shared = |host_uid: u32| {
        Scripted {
            own_uid: 501,
            ..Scripted::default()
        }
        .owners(&[Some(&[4242]), Some(&[4242])])
        .start(4242, &[Some(1_000)])
        .start(4000, &[Some(900)])
        .process(4242, Some(4000), "hook-client", &["hook-client"])
        .process(
            4000,
            Some(1),
            "codex",
            &["codex", "app-server", "--managed-daemon"],
        )
        .uid(4000, host_uid)
    };
    assert_eq!(
        resolve(&shared(501), tuple()).and_then(|peer| peer.claimant().cloned()),
        Some(PeerClaimant::SharedHost {
            parent_pid: 4000,
            start: ProcessStart::from_unix_micros(900),
        }),
        "the operator's own shared host"
    );
    let foreign = resolve(&shared(777), tuple());
    assert_eq!(
        foreign.as_ref().map(VerifiedSocketPeer::pid),
        Some(4242),
        "the socket owner stands"
    );
    assert_eq!(
        foreign.and_then(|peer| peer.claimant().cloned()),
        None,
        "another user's host proves no seat"
    );
}

/// A `codex` whose arguments read empty or not at all may be a shared host, so it proves no
/// seat. The same parent with readable arguments still does.
#[test]
fn a_codex_without_readable_arguments_proves_no_seat() {
    let claimant = |argv: Option<&[&str]>| {
        let mut table = Scripted::default()
            .owners(&[Some(&[4242]), Some(&[4242])])
            .start(4242, &[Some(1_000)])
            .start(4000, &[Some(900)])
            .process(4242, Some(4000), "hook-client", &["hook-client"])
            .process(4000, Some(1), "codex", argv.unwrap_or_default());
        if argv.is_none() {
            table.infos.get_mut(&4000).expect("the parent").argv = None;
        }
        let peer = resolve(&table, tuple()).expect("the socket owner stands");
        peer.claimant().cloned()
    };
    assert_eq!(
        claimant(Some(&["codex", "resume"])),
        Some(PeerClaimant::Cli {
            parent_pid: 4000,
            cli_pid: 4000,
            start: ProcessStart::from_unix_micros(900),
        }),
        "a session's own CLI"
    );
    assert_eq!(
        [claimant(Some(&[])), claimant(None)],
        [None, None],
        "empty, then unreadable arguments"
    );
}

/// The test process owns both ends of a real loopback connection, so the client end's
/// owner is this process, started when the OS says it started. Its own test, so the live
/// PID and start proof reds and greens independently of the scripted cases.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn real_loopback_socket_proves_this_process() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let server = listener.local_addr().expect("listener address");
    let client = std::net::TcpStream::connect(server).expect("connect loopback");
    let (_accepted, peer) = listener.accept().expect("accept loopback");
    assert_eq!(peer, client.local_addr().expect("client address"));

    let mut extensions = Extensions::new();
    extensions.insert(Admission::Admitted(api_key_caller()));
    extensions.insert(api_key_credential());
    extensions.insert(ObservedPeer(peer));
    extensions.insert(LocalAddress(server));
    let (proved, _, _) = facts(Arc::new(SystemTable), None, extensions).await;

    let proved = proved.expect("the live loopback peer is proved");
    assert_eq!(proved.pid(), std::process::id());
    assert_eq!(
        proved.start(),
        own_start(),
        "the exact start identity of this process"
    );
    assert_eq!(ownership_writes(Some(&proved)), 1);
    drop(client);
}

#[cfg(target_os = "macos")]
fn own_start() -> ProcessStart {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_bsdinfo is a C POD struct and proc_pidinfo receives its exact size.
    let written = unsafe {
        libc::proc_pidinfo(
            std::process::id() as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    assert_eq!(written, size, "this process's own BSD info");
    ProcessStart::from_unix_micros(
        info.pbi_start_tvsec as i64 * 1_000_000 + info.pbi_start_tvusec as i64,
    )
}

#[tokio::test]
async fn issuer_comes_only_from_the_verified_credential() {
    // Callers with no issuer, verified or not.
    let confined = Caller::BrowserConfined(Confinement {
        user_id: "u".into(),
        project_id: "project-1".into(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    });
    let daemon_owned = Caller::DaemonOwned {
        pipeline_execution_id: None,
        launcher: LauncherScope::unbound(),
    };
    for (label, caller) in [
        (
            "browser",
            Caller::Browser {
                user_id: "u".into(),
            },
        ),
        ("confined browser", confined),
        ("break-glass", Caller::BreakGlass),
        (
            "internal",
            Caller::Internal {
                family: "synthetic",
                on_behalf: None,
            },
        ),
        ("daemon-owned", daemon_owned),
        ("renewal", Caller::AgentRenewal(claims("session"))),
    ] {
        for proof in [CallerProof::CREDENTIAL, CallerProof::SIGNED_CAPABILITY] {
            assert_eq!(
                issuer(&caller, Some(proof), Some("owner".into())),
                None,
                "{label}: {proof:?}"
            );
        }
    }

    // A missing owner row and a failed owner lookup both leave an agent with no issuer,
    // proved by a bearer or by a signed capability; no header stands in for the owner.
    for kind in ["session", "agent"] {
        for proof in [CallerProof::CREDENTIAL, CallerProof::SIGNED_CAPABILITY] {
            assert_eq!(
                issuer(&Caller::Agent(claims(kind)), Some(proof), None),
                None,
                "{kind}: no owner, {proof:?}"
            );
        }
    }
    // A caller with no proof has no issuer, whatever its caller.
    assert_eq!(
        issuer(&api_key_caller(), None, None),
        None,
        "unverified key"
    );
    // A signed capability proves only an agent.
    assert_eq!(
        issuer(
            &api_key_caller(),
            Some(CallerProof::SIGNED_CAPABILITY),
            None
        ),
        None,
        "a key under a signed proof"
    );
    assert_eq!(
        issuer(
            &Caller::Agent(claims("session")),
            None,
            Some("owner".into())
        ),
        None,
        "unverified bearer"
    );

    // A rejected or absent credential clears any issuer already on the request.
    for (label, admission) in [
        (
            "invalid token",
            Admission::Rejected(Refusal::new(
                axum::http::StatusCode::UNAUTHORIZED,
                Some("invalid_token"),
            )),
        ),
        ("no credential", Admission::Unauthenticated),
    ] {
        let mut extensions = Extensions::new();
        extensions.insert(admission.clone());
        extensions.insert(VerifiedCredentialIssuer::MintingSession {
            session_id: "spoofed".into(),
        });
        let (_, issued, extensions) = facts(Arc::new(Scripted::default()), None, extensions).await;
        assert_eq!(issued, None, "{label}");
        assert_eq!(
            extensions.get::<Admission>(),
            Some(&admission),
            "{label}: admission kept"
        );
    }

    // A failed lookup keeps the admission and supplies no issuer.
    let bearer = admitted(
        Caller::Agent(claims("session")),
        Some(bearer_credential()),
        "127.0.0.1:53111",
    );
    let (_, issued, extensions) =
        facts(Arc::new(Scripted::default()), Some(failing_pool()), bearer).await;
    assert_eq!(issued, None, "failed owner lookup");
    assert!(
        matches!(
            extensions.get::<Admission>(),
            Some(Admission::Admitted(Caller::Agent(_)))
        ),
        "failed owner lookup keeps the admission"
    );

    // Positives: the key's user, and the session a bearer was minted for.
    assert_eq!(
        owner_machine(&api_key_caller()),
        None,
        "a key needs no owner lookup"
    );
    assert_eq!(
        issuer(&api_key_caller(), Some(CallerProof::CREDENTIAL), None),
        Some(VerifiedCredentialIssuer::MachineOwner {
            user_id: "key-user".into()
        }),
        "API key"
    );
    for kind in ["session", "agent"] {
        let caller = Caller::Agent(claims(kind));
        assert_eq!(
            owner_machine(&caller),
            Some(MACHINE),
            "{kind}: owner looked up"
        );
        // The positive control of the no-owner arm, and the same issuer for the same
        // claims whichever proof admitted them.
        for proof in [CallerProof::CREDENTIAL, CallerProof::SIGNED_CAPABILITY] {
            assert_eq!(
                issuer(&caller, Some(proof), Some("owner".into())),
                Some(VerifiedCredentialIssuer::MintingSession {
                    session_id: "minted-session".into()
                }),
                "{kind} token, {proof:?}"
            );
        }
    }

    // Through the door: a spoofed issuer already on the request is replaced by the
    // verified one, and the forged wire's session, user and issuer fields change nothing.
    let mut spoofed = admitted(
        api_key_caller(),
        Some(api_key_credential()),
        "127.0.0.1:53111",
    );
    spoofed.insert(VerifiedCredentialIssuer::MintingSession {
        session_id: "spoofed".into(),
    });
    let (_, issued, _) = facts(Arc::new(Scripted::default()), None, spoofed).await;
    assert_eq!(
        issued,
        Some(VerifiedCredentialIssuer::MachineOwner {
            user_id: "key-user".into()
        }),
        "attached from the verified key"
    );
}

/// A probe that reports each start, then holds until released, so a test can cancel the
/// reader that started it while the observation is still running.
struct HeldProbe {
    calls: AtomicUsize,
    started: tokio::sync::mpsc::UnboundedSender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    panics: bool,
}

impl SocketPeerProbe for HeldProbe {
    fn probe(&self) -> Option<VerifiedSocketPeer> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _ = self.started.send(());
        let _ = self.release.lock().expect("release lock").recv();
        assert!(!self.panics, "the probe fails mid-observation");
        Some(VerifiedSocketPeer::new(
            4242,
            ProcessStart::from_unix_micros(1_000),
            None,
        ))
    }
}

fn pending_parts(pending: &PendingSocketPeer) -> axum::http::request::Parts {
    let mut request = Request::new(());
    request.extensions_mut().insert(pending.clone());
    request.into_parts().0
}

#[tokio::test]
async fn the_socket_observation_runs_once_even_when_its_first_reader_is_cancelled() {
    for panics in [false, true] {
        let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let probe = Arc::new(HeldProbe {
            calls: AtomicUsize::new(0),
            started: started_tx,
            release: Mutex::new(release_rx),
            panics,
        });
        let pending = PendingSocketPeer::new(probe.clone());

        // The first reader starts the observation and is cancelled while it runs.
        let first_parts = pending_parts(&pending);
        let first = tokio::spawn(async move { verified_socket_peer(&first_parts).await });
        started.recv().await.expect("the observation started");
        first.abort();
        assert!(first.await.is_err_and(|error| error.is_cancelled()));

        // A second reader asks after the cancellation. Two releases are sent so a second
        // probe, if one ever ran, would finish and be counted rather than hang.
        let second_parts = pending_parts(&pending);
        let second = tokio::spawn(async move { verified_socket_peer(&second_parts).await });
        release.send(()).expect("release the probe");
        release.send(()).expect("release a second probe");
        let answer = second.await.expect("the second reader finishes");
        let later = verified_socket_peer(&pending_parts(&pending)).await;

        let expected = (!panics)
            .then(|| VerifiedSocketPeer::new(4242, ProcessStart::from_unix_micros(1_000), None));
        assert_eq!(
            answer, expected,
            "panics={panics}: the one observation's answer"
        );
        assert_eq!(later, expected, "panics={panics}: later readers reuse it");
        assert_eq!(
            probe.calls.load(Ordering::SeqCst),
            1,
            "panics={panics}: one probe"
        );
    }
}

// The owner scan, one arm per test, each beside a positive control (coordinator ruling
// d8045776). This daemon runs as 501. Pid 77 runs as 501, pid 900 as root (a set-user-id
// `login` whose real user is 501 included), and every other pid's user is unknown.
/// This daemon's effective user.
const OWN_EUID: u32 = 501;
const HOLDER: (u32, Holding) = (4242, Holding::Holds);
const SECOND_HOLDER: (u32, Holding) = (4243, Holding::Holds);

fn effective_uid(pid: u32) -> Option<u32> {
    match pid {
        77 => Some(OWN_EUID),
        900 => Some(0),
        _ => None,
    }
}

/// The peer fact the resolver proves when both socket reads see this scan.
fn scan_fact(scan: &[(u32, Holding)]) -> Option<VerifiedSocketPeer> {
    let owners = complete_owners(scan.iter().copied(), OWN_EUID, effective_uid);
    owners_fact(&[owners.as_deref(), owners.as_deref()])
}

fn owners_fact(reads: &[Option<&[u32]>]) -> Option<VerifiedSocketPeer> {
    let table = Scripted::default()
        .owners(reads)
        .start(4242, &[Some(1_000)])
        .start(4243, &[Some(2_000)]);
    resolve(&table, tuple())
}

#[test]
fn an_unread_process_of_this_user_proves_nothing() {
    assert_eq!(scan_fact(&[HOLDER, (77, Holding::Unread)]), None);
    assert!(scan_fact(&[HOLDER, (77, Holding::Clear)]).is_some());
}

#[test]
fn an_unread_process_of_an_unknown_user_proves_nothing() {
    assert_eq!(scan_fact(&[HOLDER, (78, Holding::Unread)]), None);
    assert!(scan_fact(&[HOLDER, (78, Holding::Clear)]).is_some());
}

#[test]
fn an_unreadable_listing_proves_nothing() {
    // A failed listing call returns no entries and is no listing.
    assert_eq!(whole_listing(-1, 64), None);
    assert_eq!(whole_listing(0, 64), None);
    assert_eq!(whole_listing(10, 64), Some(10));
    // A scan with no listing, on either read, proves no peer.
    assert_eq!(owners_fact(&[None, Some(&[4242])]), None);
    assert_eq!(owners_fact(&[Some(&[4242]), None]), None);
    assert!(owners_fact(&[Some(&[4242]), Some(&[4242])]).is_some());
}

#[test]
fn a_listing_that_fills_its_buffer_proves_nothing() {
    assert_eq!(
        whole_listing(64, 64),
        None,
        "a full buffer may be cut short"
    );
    assert_eq!(whole_listing(65, 64), None);
    assert_eq!(whole_listing(63, 64), Some(63));
    // A cut listing proves nothing whoever runs the process: unlike a refused read, it
    // is not passed over for another user.
    assert_eq!(scan_fact(&[HOLDER, (900, Holding::Incomplete)]), None);
    assert_eq!(scan_fact(&[HOLDER, (77, Holding::Incomplete)]), None);
    assert_eq!(scan_fact(&[HOLDER, (78, Holding::Incomplete)]), None);
    assert!(scan_fact(&[HOLDER, (900, Holding::Unread)]).is_some());
}

#[test]
fn another_users_unread_process_is_passed_over_and_one_readable_owner_is_still_needed() {
    assert!(scan_fact(&[HOLDER, (900, Holding::Unread)]).is_some());
    assert_eq!(
        scan_fact(&[(900, Holding::Unread)]),
        None,
        "no readable owner"
    );
    assert_eq!(
        scan_fact(&[HOLDER, SECOND_HOLDER, (900, Holding::Unread)]),
        None,
        "two readable owners"
    );
}

#[test]
fn zero_or_two_readable_owners_prove_nothing() {
    assert_eq!(scan_fact(&[(55, Holding::Clear)]), None);
    assert_eq!(scan_fact(&[HOLDER, SECOND_HOLDER]), None);
    assert!(scan_fact(&[HOLDER, (55, Holding::Clear)]).is_some());
}

// An inconclusive scan is repeated; an answer never is.

/// The table that answers the resolver's socket-owner scans with `scans`, in order. The
/// holder is readable and has no parent.
fn scanned(scans: &[&[(u32, Holding)]]) -> Scripted {
    let owners: Vec<_> = scans
        .iter()
        .map(|scan| complete_owners(scan.iter().copied(), OWN_EUID, effective_uid))
        .collect();
    let owners: Vec<_> = owners.iter().map(Option::as_deref).collect();
    Scripted::default()
        .owners(&owners)
        .start(4242, &[Some(1_000)])
        .start(4243, &[Some(2_000)])
        .process(4242, None, "a-hook", &["a-hook"])
}

/// A process of this user that could not be read completely, beside the holder.
const CUT: &[(u32, Holding)] = &[HOLDER, (77, Holding::Incomplete)];
const WHOLE: &[(u32, Holding)] = &[HOLDER, (77, Holding::Clear)];

#[test]
fn an_incomplete_scan_is_repeated_until_a_whole_one_proves_the_owner() {
    for (label, scans) in [
        ("first look", &[CUT, WHOLE, WHOLE][..]),
        ("second look", &[WHOLE, CUT, WHOLE]),
        ("both looks", &[CUT, WHOLE, CUT, WHOLE]),
        ("first look, twice", &[CUT, CUT, WHOLE, WHOLE]),
    ] {
        let table = scanned(scans);
        let peer = resolve(&table, tuple());
        assert_eq!(
            peer,
            Some(VerifiedSocketPeer::new(
                4242,
                ProcessStart::from_unix_micros(1_000),
                None
            )),
            "{label}"
        );
        assert_eq!(table.scans.load(Ordering::SeqCst), scans.len(), "{label}");
    }
}

#[test]
fn a_persistently_incomplete_scan_is_refused_after_two_repeats() {
    for (label, scans, ran) in [
        ("first look", &[CUT, CUT, CUT, WHOLE, WHOLE][..], 3),
        ("second look", &[WHOLE, CUT, CUT, CUT, WHOLE], 4),
        // The two looks share the repeats.
        ("both looks", &[CUT, CUT, WHOLE, CUT, WHOLE], 4),
    ] {
        let table = scanned(scans);
        assert_eq!(resolve(&table, tuple()), None, "{label}");
        assert_eq!(table.scans.load(Ordering::SeqCst), ran, "{label}");
    }
}

#[test]
fn a_whole_scan_that_proves_no_owner_is_never_repeated() {
    let nobody: &[(u32, Holding)] = &[(55, Holding::Clear)];
    let two: &[(u32, Holding)] = &[HOLDER, SECOND_HOLDER];
    let other: &[(u32, Holding)] = &[SECOND_HOLDER];
    for (label, scans, ran) in [
        ("no owner", &[nobody, WHOLE, WHOLE][..], 1),
        ("two owners", &[two, WHOLE, WHOLE], 1),
        ("no owner any more", &[WHOLE, nobody, WHOLE], 2),
        ("a second owner", &[WHOLE, two, WHOLE], 2),
        ("a changed owner", &[WHOLE, other, WHOLE], 2),
        ("no owner after a repeat", &[CUT, nobody, WHOLE, WHOLE], 2),
        ("two owners after a repeat", &[CUT, two, WHOLE, WHOLE], 2),
        (
            "a changed owner after a repeat",
            &[WHOLE, CUT, other, WHOLE],
            3,
        ),
    ] {
        let table = scanned(scans);
        assert_eq!(resolve(&table, tuple()), None, "{label}");
        assert_eq!(table.scans.load(Ordering::SeqCst), ran, "{label}");
    }
}

#[test]
fn an_incomplete_scan_is_not_repeated_after_a_second() {
    let mut table = scanned(&[CUT, WHOLE, WHOLE]);
    table.scan_time = Duration::from_millis(1_100);
    assert_eq!(resolve(&table, tuple()), None);
    assert_eq!(table.scans.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What resolving over `table` logs.
fn logged(table: &Scripted) -> String {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || resolve(table, tuple()));
    let bytes = log.0.lock().unwrap().clone();
    String::from_utf8(bytes).expect("the log is text")
}

#[test]
fn a_refusal_logs_its_class_and_nothing_a_process_was_started_with() {
    let nobody: &[(u32, Holding)] = &[(55, Holding::Clear)];
    let two: &[(u32, Holding)] = &[HOLDER, SECOND_HOLDER];
    let other: &[(u32, Holding)] = &[SECOND_HOLDER];
    let no_start = || scanned(&[WHOLE, WHOLE]).start(4242, &[None]);
    let restarted = || scanned(&[WHOLE, WHOLE]).start(4242, &[Some(1_000), Some(1_001)]);
    for (class, table) in [
        ("incomplete_scan", scanned(&[CUT, CUT, CUT])),
        ("no_owner", scanned(&[nobody])),
        ("several_owners", scanned(&[two])),
        ("owner_changed", scanned(&[WHOLE, other])),
        ("owner_changed", restarted()),
        ("start_unread", no_start()),
    ] {
        let table = table
            .process(4242, Some(41), "a-hook", &["a-hook", "synthetic-argument"])
            .process(41, None, "a-shell", &["a-shell", "synthetic-argument"]);
        let log = logged(&table);
        assert_eq!(log.lines().count(), 1, "{class}: {log}");
        assert!(
            log.contains(&format!("class=\"{class}\"")),
            "{class}: {log}"
        );
        for private in ["synthetic-argument", "a-hook", "a-shell"] {
            assert!(!log.contains(private), "{class}: {log}");
        }
    }
    assert_eq!(logged(&scanned(&[WHOLE, WHOLE])), "", "a proved owner");
}

// The owner stands, but a read on the way to its CLI failed: that is not a missing parent.

const HOOK: u32 = 4242;
const CLI: u32 = 4000;

/// A proved hook process under the CLI `name`, which started at 900.
fn seat(name: &str) -> Scripted {
    scanned(&[WHOLE, WHOLE])
        .start(CLI, &[Some(900)])
        .process(HOOK, Some(CLI), "hook-client", &["hook-client"])
        .process(CLI, Some(3000), name, &[name, "resume"])
        .process(3000, Some(1), "a-shell", &["a-shell"])
}

impl Scripted {
    fn first(self, pid: u32, answers: &[Option<ProcessInfo>]) -> Self {
        let answers = answers.iter().cloned().collect();
        self.early_infos.lock().unwrap().insert(pid, answers);
        self
    }

    fn reads_of(&self, pid: u32) -> usize {
        let reads = self.info_reads.lock().unwrap();
        reads.iter().filter(|read| **read == pid).count()
    }
}

fn claimant_of(table: &Scripted) -> Option<PeerClaimant> {
    let peer = resolve(table, tuple()).expect("the socket owner stands");
    peer.claimant().cloned()
}

fn cli(parent_pid: u32, cli_pid: u32) -> Option<PeerClaimant> {
    Some(PeerClaimant::Cli {
        parent_pid,
        cli_pid,
        start: ProcessStart::from_unix_micros(900),
    })
}

#[test]
fn a_claimant_that_could_not_be_read_is_read_again() {
    let unread_arguments = ProcessInfo {
        parent: Some(3000),
        name: "codex".to_owned(),
        argv: None,
    };
    let droid = || {
        seat("droid")
            .process(3000, Some(1), "droid", &["droid"])
            .start(3000, &[Some(900)])
    };
    for (label, table, claimant) in [
        (
            "the hook",
            seat("a-cli").first(HOOK, &[None]),
            cli(CLI, CLI),
        ),
        (
            "its parent",
            seat("a-cli").first(CLI, &[None]),
            cli(CLI, CLI),
        ),
        (
            "its parent, twice",
            seat("a-cli").first(CLI, &[None, None]),
            cli(CLI, CLI),
        ),
        (
            "the arguments of a codex",
            seat("codex").first(CLI, &[Some(unread_arguments)]),
            cli(CLI, CLI),
        ),
        (
            "the parent's start",
            seat("a-cli").start(CLI, &[None, Some(900)]),
            cli(CLI, CLI),
        ),
        (
            "the process above a droid",
            droid().first(3000, &[None]),
            cli(CLI, 3000),
        ),
    ] {
        assert_eq!(claimant_of(&table), claimant, "{label}");
        // Only the claimant is read again, not the sockets.
        assert_eq!(table.scans.load(Ordering::SeqCst), 2, "{label}");
    }
}

#[test]
fn a_claimant_that_stays_unread_proves_no_cli_and_logs_its_class() {
    let unread = || {
        let mut table = seat("a-cli");
        table.infos.remove(&CLI);
        table
    };
    let table = unread();
    assert_eq!(claimant_of(&table), None);
    assert_eq!(table.reads_of(CLI), 3, "one read and two repeats");

    let log = logged(&unread());
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("class=\"claimant_unread\""), "{log}");
    for private in ["hook-client", "a-cli", "resume"] {
        assert!(!log.contains(private), "{log}");
    }
}

/// A hook under a droid whose own parent, 3000, runs as `euid` and cannot be read. The
/// daemon's real user is 0 and its effective user 501, so a mix-up of the two shows.
fn droid_below_unread(euid: Option<u32>) -> Scripted {
    let mut table = seat("droid");
    table.infos.remove(&3000);
    table.own_euid = OWN_EUID;
    table.euids.extend(euid.map(|euid| (3000, euid)));
    table
}

#[test]
fn a_droid_below_another_users_unread_process_is_its_own_cli() {
    let table = droid_below_unread(Some(0));
    assert_eq!(claimant_of(&table), cli(CLI, CLI));
    assert_eq!(table.reads_of(3000), 3, "one read and two repeats");
    assert_eq!(*table.euid_reads.lock().unwrap(), [3000], "asked once");
    assert_eq!(logged(&droid_below_unread(Some(0))), "");
}

#[test]
fn a_droid_below_an_unread_process_of_this_or_an_unknown_user_proves_no_cli() {
    for (label, euid) in [("this user", Some(OWN_EUID)), ("an unknown user", None)] {
        assert_eq!(claimant_of(&droid_below_unread(euid)), None, "{label}");
        let log = logged(&droid_below_unread(euid));
        assert_eq!(log.lines().count(), 1, "{label}: {log}");
        assert!(log.contains("class=\"claimant_unread\""), "{label}: {log}");
    }
}

#[test]
fn another_users_process_settles_only_the_walk_above_a_droid() {
    // One that is read on a repeat is judged as before, without its user.
    let table = droid_below_unread(Some(0))
        .process(3000, Some(1), "droid", &["droid"])
        .start(3000, &[Some(900)])
        .first(3000, &[None]);
    assert_eq!(claimant_of(&table), cli(CLI, 3000), "read on a repeat");
    assert!(table.euid_reads.lock().unwrap().is_empty());

    // The hook's own parent stays unread, whoever runs it.
    let mut table = droid_below_unread(None);
    table.infos.remove(&CLI);
    table.euids.insert(CLI, 0);
    assert_eq!(claimant_of(&table), None, "the hook's own parent");
}

#[test]
fn the_scans_and_the_claimant_share_the_repeats() {
    let mut table = scanned(&[CUT, CUT, WHOLE, WHOLE])
        .start(CLI, &[Some(900)])
        .process(HOOK, Some(CLI), "hook-client", &["hook-client"]);
    table = table
        .process(CLI, Some(1), "a-cli", &["a-cli"])
        .first(CLI, &[None]);
    assert_eq!(claimant_of(&table), None);
    assert_eq!(table.reads_of(CLI), 1);
}

#[test]
fn the_second_look_runs_after_the_last_claimant_read() {
    let other: &[(u32, Holding)] = &[SECOND_HOLDER];
    let table = scanned(&[WHOLE, other])
        .start(CLI, &[Some(900)])
        .process(HOOK, Some(CLI), "hook-client", &["hook-client"])
        .process(CLI, Some(1), "a-cli", &["a-cli"])
        .first(CLI, &[None]);
    assert_eq!(resolve(&table, tuple()), None, "a changed owner");
    let looks = table.scans.load(Ordering::SeqCst);
    assert_eq!((table.reads_of(HOOK), looks), (2, 2));
}

#[test]
fn a_parent_that_was_read_and_is_no_seat_is_not_read_again() {
    let host = &["codex", "app-server", "--managed-daemon"];
    let table = seat("codex")
        .process(CLI, Some(1), "codex", host)
        .uid(CLI, 502);
    assert_eq!(logged(&table), "");
    assert_eq!(table.reads_of(CLI), 1);

    let table = seat("codex").process(CLI, Some(1), "codex", &[]);
    assert_eq!(logged(&table), "", "empty arguments");
    assert_eq!(table.reads_of(CLI), 1, "empty arguments");
}

#[test]
fn a_parent_that_is_absent_proves_no_cli_at_once() {
    let orphan = |parent| {
        let hook = scanned(&[WHOLE, WHOLE]);
        hook.process(HOOK, parent, "hook-client", &["hook-client"])
    };
    // macOS never lets this user read process 1, which adopts a hook whose parent exited.
    for (label, parent) in [("no parent", None), ("adopted by process 1", Some(1))] {
        assert_eq!(claimant_of(&orphan(parent)), None, "{label}");
        let table = orphan(parent);
        assert_eq!(logged(&table), "", "{label}");
        assert_eq!(table.reads_of(HOOK), 1, "{label}");
    }

    // A parent that exits while it is read is absent on the next read.
    let before = ProcessInfo {
        parent: Some(CLI),
        name: "hook-client".to_owned(),
        argv: None,
    };
    let table = orphan(Some(1)).first(HOOK, &[Some(before)]);
    assert_eq!(logged(&table), "", "an exited parent");
    assert_eq!(table.reads_of(HOOK), 2, "an exited parent");
}
