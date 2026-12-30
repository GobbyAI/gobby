//! The verified socket peer and credential issuer facts the front door attaches after
//! admission.
//!
//! The issuer is decided at once from the verified admission. The peer is attached as a
//! pending observation of the accepted socket's endpoints, which the OS is asked about
//! only when a consumer reads it, so traffic that never asks pays no process scan.

use std::cell::Cell;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::Request;
use gobby_core::admission::{
    Admission, Caller, PeerClaimant, PendingSocketPeer, ProcessStart, SocketPeerProbe,
    VerifiedCredentialIssuer, VerifiedSocketPeer,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::process_identity::{
    ProcessInfo, is_codex_shared_host, is_single_session_cli, process_info, stable_cli_pid_with,
};

use super::admission::CallerProof;
use super::browser_testing::{LocalAddress, ObservedPeer};
use crate::mcp::authority::machine_owner;

// One reader per platform; the Windows file also serves any platform without one.
#[cfg_attr(target_os = "macos", path = "peer_identity/macos.rs")]
#[cfg_attr(target_os = "linux", path = "peer_identity/linux.rs")]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    path = "peer_identity/windows.rs"
)]
mod os;

/// The accepted connection, oriented from the client: `client` is the peer's endpoint and
/// `server` is the daemon's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AcceptedTuple {
    pub(crate) client: SocketAddr,
    pub(crate) server: SocketAddr,
}

/// What one process's descriptors showed an OS reader about an accepted tuple.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(dead_code, reason = "only the platform readers scan processes")
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holding {
    /// It holds the tuple's client socket.
    Holds,
    /// It holds no such socket, or it exited or closed the descriptor during the scan.
    Clear,
    /// A read the OS refused for want of permission: the process may hold the socket.
    Unread,
    /// Any other failed read, including a listing that filled its buffer and may have been
    /// cut short. Unlike a refusal, it proves nothing whoever runs the process.
    Incomplete,
}

/// The pids holding the socket, or `None` when a process that might hold it went unread.
/// An unread process is passed over only when `effective_uid` reports an effective user
/// other than `own_euid`, the daemon's effective user: without privilege the OS hides
/// those processes' descriptors from this daemon, as it hides them from Python, so they
/// are outside every observation either can make. An unread process running as this
/// daemon's effective user, or whose user is unknown, leaves ownership unproven, and so
/// does an incomplete read (any failure but a refusal), whoever runs the process.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux")),
    allow(dead_code, reason = "only the platform readers scan processes")
)]
fn complete_owners(
    scan: impl IntoIterator<Item = (u32, Holding)>,
    own_euid: u32,
    effective_uid: impl Fn(u32) -> Option<u32>,
) -> Option<Vec<u32>> {
    let mut owners = Vec::new();
    for (pid, holding) in scan {
        match holding {
            Holding::Holds => owners.push(pid),
            Holding::Clear => {}
            Holding::Unread if effective_uid(pid).is_some_and(|uid| uid != own_euid) => {}
            Holding::Unread | Holding::Incomplete => return None,
        }
    }
    Some(owners)
}

/// The number of entries a listing call returned into a buffer with room for `room`, or
/// `None` when the call failed or filled the buffer, which may have cut the listing short.
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "only the macOS reader lists into a fixed buffer")
)]
fn whole_listing(entries: isize, room: usize) -> Option<usize> {
    usize::try_from(entries)
        .ok()
        .filter(|entries| *entries > 0 && *entries < room)
}

/// What the OS reports about processes and their sockets. Every read may fail; a failure
/// is an answer of `None`, never a guess.
pub(crate) trait ProcessTable: Send + Sync {
    /// The pids holding an open TCP socket whose local endpoint is `tuple.client` and
    /// whose remote endpoint is `tuple.server`, or `None` when the table cannot be read.
    fn socket_owners(&self, tuple: AcceptedTuple) -> Option<Vec<u32>>;
    /// The process's exact start identity.
    fn start(&self, pid: u32) -> Option<ProcessStart>;
    /// The process's parent, name and arguments.
    fn info(&self, pid: u32) -> Option<ProcessInfo>;
    /// The process's real user id.
    fn real_uid(&self, pid: u32) -> Option<u32>;
    /// This daemon's real user id.
    fn own_uid(&self) -> u32;
    /// The process's effective user id, which the OS also gives for another user's process.
    fn effective_uid(&self, pid: u32) -> Option<u32>;
    /// This daemon's effective user id.
    fn own_euid(&self) -> u32;
}

/// The host's process table.
pub(crate) struct SystemTable;

impl ProcessTable for SystemTable {
    fn socket_owners(&self, tuple: AcceptedTuple) -> Option<Vec<u32>> {
        os::socket_owners(tuple)
    }

    fn start(&self, pid: u32) -> Option<ProcessStart> {
        os::start(pid)
    }

    fn info(&self, pid: u32) -> Option<ProcessInfo> {
        process_info(pid)
    }

    fn real_uid(&self, pid: u32) -> Option<u32> {
        os::real_uid(pid)
    }

    fn own_uid(&self) -> u32 {
        os::own_uid()
    }

    fn effective_uid(&self, pid: u32) -> Option<u32> {
        os::effective_uid(pid)
    }

    fn own_euid(&self) -> u32 {
        os::own_euid()
    }
}

/// The accepted tuple when both endpoints are loopback in one address family, after
/// canonicalizing an IPv4-mapped IPv6 address; otherwise `None`.
pub(crate) fn local_tuple(peer: SocketAddr, local: SocketAddr) -> Option<AcceptedTuple> {
    let canonical =
        |address: SocketAddr| SocketAddr::new(address.ip().to_canonical(), address.port());
    let (client, server) = (canonical(peer), canonical(local));
    let local_pair = client.is_ipv4() == server.is_ipv4()
        && client.ip().is_loopback()
        && server.ip().is_loopback();
    local_pair.then_some(AcceptedTuple { client, server })
}

/// The reads one resolution may still repeat. A busy host can cut a read short; only such an
/// inconclusive read is repeated, never an answer.
struct Repeats {
    left: u8,
    until: Instant,
}

impl Repeats {
    fn new() -> Self {
        Self {
            left: 2,
            until: Instant::now() + Duration::from_secs(1),
        }
    }

    /// Whether one more read may run, which this call then counts.
    fn take(&mut self) -> bool {
        let granted = self.left > 0 && Instant::now() < self.until;
        if granted {
            self.left -= 1;
        }
        granted
    }
}

/// The one live owner of `tuple`'s client socket, with its claimant, or `None` when the
/// table misses, refuses, finds more than one owner, or reads a different owner or start
/// on the second look. Each refusal logs its class and nothing about any process.
pub(crate) fn resolve(
    table: &dyn ProcessTable,
    tuple: AcceptedTuple,
) -> Option<VerifiedSocketPeer> {
    prove(table, tuple)
        .inspect_err(|class| tracing::warn!(class, "could not prove the socket peer"))
        .ok()
}

/// [`resolve`], with the class of a refusal.
fn prove(
    table: &dyn ProcessTable,
    tuple: AcceptedTuple,
) -> Result<VerifiedSocketPeer, &'static str> {
    let mut repeats = Repeats::new();
    let pid = sole_owner(table, tuple, &mut repeats)?;
    let start = table.start(pid).ok_or("start_unread")?;
    let claimant = loop {
        match claimant(table, pid) {
            Err(_) if repeats.take() => {}
            read => break read,
        }
    };
    // The second look: the same one owner, started at the same instant, so a socket that
    // closed or a pid reused while the claimant was read proves nothing.
    if sole_owner(table, tuple, &mut repeats)? != pid
        || table.start(pid).ok_or("start_unread")? != start
    {
        return Err("owner_changed");
    }
    let claimant = match claimant {
        Ok(claimant) => claimant,
        // Another user's process is not this droid's TUI, so the droid is its own CLI.
        Err(Unread::AboveDroid { above, claimant })
            if table
                .effective_uid(above)
                .is_some_and(|uid| uid != table.own_euid()) =>
        {
            Some(claimant)
        }
        Err(_) => {
            tracing::warn!(
                class = "claimant_unread",
                "could not read the socket peer's CLI"
            );
            None
        }
    };
    Ok(VerifiedSocketPeer::new(pid, start, claimant))
}

/// Proves that `pid` alone holds the server's end of `connection`, before and after
/// `holds_record` confirmed that it is still the recorded process. `connection` is this
/// process's own, oriented from the client. The error is the class of the doubt.
pub(crate) fn prove_server(
    table: &dyn ProcessTable,
    connection: AcceptedTuple,
    pid: u32,
    holds_record: impl Fn() -> bool,
) -> Result<(), &'static str> {
    // The table finds the holder of a tuple's `client` end, so the ends trade places.
    let tuple = AcceptedTuple {
        client: connection.server,
        server: connection.client,
    };
    let mut repeats = Repeats::new();
    let mut owned = || match sole_owner(table, tuple, &mut repeats)? {
        owner if owner == pid => Ok(()),
        _ => Err("owner_mismatch"),
    };
    owned()?;
    if !holds_record() {
        return Err("identity_changed");
    }
    owned()
}

/// The only pid holding the socket; a socket two processes share has no one owner.
fn sole_owner(
    table: &dyn ProcessTable,
    tuple: AcceptedTuple,
    repeats: &mut Repeats,
) -> Result<u32, &'static str> {
    let mut owners = loop {
        if let Some(owners) = table.socket_owners(tuple) {
            break owners;
        }
        if !repeats.take() {
            return Err("incomplete_scan");
        }
    };
    owners.sort_unstable();
    owners.dedup();
    match owners.as_slice() {
        [pid] => Ok(*pid),
        [] => Err("no_owner"),
        [_, _, ..] => Err("several_owners"),
    }
}

/// A read on the way to the claimant failed.
enum Unread {
    /// Nothing is known about the claimant.
    Claimant,
    /// Only `above`, the process above a droid, went unread. `claimant` is the droid itself,
    /// which stands unless `above` may be its TUI.
    AboveDroid { above: u32, claimant: PeerClaimant },
}

/// The process that adopts one whose parent exited. An unprivileged daemon may be refused
/// every read of it, so when it cannot be read it counts as no parent.
const INIT_PID: u32 = 1;

/// The CLI the socket owner's parent proves, as Python's claimant resolves it
/// (`hooks/session_claimant.py:159-184`): none when the parent is missing or is a shared
/// host of another user. A `codex` whose arguments read empty may be a shared host, so it
/// proves nothing either.
fn claimant(table: &dyn ProcessTable, pid: u32) -> Result<Option<PeerClaimant>, Unread> {
    let Some(parent_pid) = table.info(pid).ok_or(Unread::Claimant)?.parent else {
        return Ok(None);
    };
    let parent = match table.info(parent_pid) {
        Some(parent) => parent,
        None if parent_pid == INIT_PID => return Ok(None),
        None => return Err(Unread::Claimant),
    };
    if is_codex_shared_host(&parent) {
        // The worker is the operator's own; another user's worker proves nothing.
        if table.real_uid(parent_pid).ok_or(Unread::Claimant)? != table.own_uid() {
            return Ok(None);
        }
        let start = table.start(parent_pid).ok_or(Unread::Claimant)?;
        return Ok(Some(PeerClaimant::SharedHost { parent_pid, start }));
    }
    if !is_single_session_cli(&parent) {
        // Without its arguments the parent was not judged; with empty ones it was.
        return parent.argv.map(|_| None).ok_or(Unread::Claimant);
    }
    // The walk keeps the parent when the process above it cannot be read, so note that here.
    let unread = Cell::new(None);
    let cli_pid = stable_cli_pid_with(parent_pid, |pid| {
        let info = table.info(pid);
        if info.is_none() && pid != INIT_PID {
            unread.set(Some(pid));
        }
        info
    })
    .ok_or(Unread::Claimant)?;
    let start = table.start(cli_pid).ok_or(Unread::Claimant)?;
    let claimant = PeerClaimant::Cli {
        parent_pid,
        cli_pid,
        start,
    };
    match unread.get() {
        Some(above) => Err(Unread::AboveDroid { above, claimant }),
        None => Ok(Some(claimant)),
    }
}

struct TableProbe {
    table: Arc<dyn ProcessTable>,
    tuple: AcceptedTuple,
}

impl SocketPeerProbe for TableProbe {
    fn probe(&self) -> Option<VerifiedSocketPeer> {
        resolve(self.table.as_ref(), self.tuple)
    }
}

/// The pending peer observation for an accepted tuple.
pub(crate) fn pending(table: Arc<dyn ProcessTable>, tuple: AcceptedTuple) -> PendingSocketPeer {
    PendingSocketPeer::new(Arc::new(TableProbe { table, tuple }))
}

/// The machine whose owner an admitted caller's issuer depends on, if any.
pub(crate) fn owner_machine(caller: &Caller) -> Option<&str> {
    match caller {
        Caller::Agent(claims) => Some(&claims.machine_id),
        // A key names its user directly; every other caller has no issuer to look up.
        Caller::ApiKey { .. }
        | Caller::Browser { .. }
        | Caller::BrowserConfined(_)
        | Caller::BreakGlass
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_)
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. } => None,
    }
}

/// The issuer of a caller admission proved, or `None` without a proof. `owner` is the
/// machine owner looked up for [`owner_machine`]; a missing owner and a failed lookup are
/// both `None`, which leaves an agent with no issuer (`servers/auth_service.py:447-455`).
/// A bearer and a signed capability give the same claims the same issuer, the session
/// they were minted for (`servers/auth_service.py:538-545`).
pub(crate) fn issuer(
    caller: &Caller,
    proof: Option<CallerProof>,
    owner: Option<String>,
) -> Option<VerifiedCredentialIssuer> {
    let proof = proof?;
    match caller {
        Caller::ApiKey { user_id, .. } => matches!(proof, CallerProof::Credential(_)).then(|| {
            VerifiedCredentialIssuer::MachineOwner {
                user_id: user_id.clone(),
            }
        }),
        Caller::Agent(claims) => owner.map(|_| VerifiedCredentialIssuer::MintingSession {
            session_id: claims.session_id.clone(),
        }),
        // A cookie, break-glass, a renewal, a runtime grant and in-process work carry no
        // issuer.
        Caller::Browser { .. }
        | Caller::BrowserConfined(_)
        | Caller::BreakGlass
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_)
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. } => None,
    }
}

/// Replace both facts on `request` after its admission, which its extensions hold, with
/// `proof`, what admission says proved the caller: the OS is read through `table` and
/// machine owners through `pool`. The whole request is in hand, and only the admission and
/// the accepted socket's endpoints the door observed are read; no header, body or
/// credential extension is.
pub(crate) async fn attach_facts<B>(
    table: Arc<dyn ProcessTable>,
    pool: Option<Arc<Pool>>,
    request: &mut Request<B>,
    proof: Option<CallerProof>,
) {
    let extensions = request.extensions_mut();
    extensions.remove::<VerifiedCredentialIssuer>();
    extensions.remove::<PendingSocketPeer>();
    let Some(Admission::Admitted(caller)) = extensions.get::<Admission>().cloned() else {
        return;
    };
    let owner = match (owner_machine(&caller).filter(|_| proof.is_some()), pool) {
        (Some(machine), Some(pool)) => machine_owner(&pool, machine).await,
        _ => None,
    };
    if let Some(issuer) = issuer(&caller, proof, owner) {
        extensions.insert(issuer);
    }
    let tuple = match (
        extensions.get::<ObservedPeer>(),
        extensions.get::<LocalAddress>(),
    ) {
        (Some(ObservedPeer(peer)), Some(LocalAddress(local))) => local_tuple(*peer, *local),
        _ => None,
    };
    if let Some(tuple) = tuple {
        extensions.insert(pending(table, tuple));
    }
}

#[cfg(test)]
#[path = "peer_identity/tests.rs"]
mod tests;
