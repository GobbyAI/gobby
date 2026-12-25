//! The verified socket peer and credential issuer facts the front door attaches after
//! admission.
//!
//! The issuer is decided at once from the verified admission. The peer is attached as a
//! pending observation of the accepted socket's endpoints, which the OS is asked about
//! only when a consumer reads it, so traffic that never asks pays no process scan.

use std::net::SocketAddr;
use std::sync::Arc;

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

/// The one live owner of `tuple`'s client socket, with its claimant, or `None` when the
/// table misses, refuses, finds more than one owner, or reads a different owner or start
/// on the second look.
pub(crate) fn resolve(
    table: &dyn ProcessTable,
    tuple: AcceptedTuple,
) -> Option<VerifiedSocketPeer> {
    let pid = sole_owner(table.socket_owners(tuple)?)?;
    let start = table.start(pid)?;
    let claimant = claimant(table, pid);
    // The second look: the same one owner, started at the same instant, so a socket that
    // closed or a pid reused while the claimant was read proves nothing.
    let stable = sole_owner(table.socket_owners(tuple)?)? == pid && table.start(pid)? == start;
    stable.then(|| VerifiedSocketPeer::new(pid, start, claimant))
}

/// The only pid among `owners`; a socket two processes share has no one owner.
fn sole_owner(mut owners: Vec<u32>) -> Option<u32> {
    owners.sort_unstable();
    owners.dedup();
    match owners.as_slice() {
        [pid] => Some(*pid),
        [] | [_, _, ..] => None,
    }
}

/// The CLI the socket owner's parent proves, as Python's claimant resolves it
/// (`hooks/session_claimant.py:159-184`): none when the parent is missing or cannot be
/// read, or is a shared host of another user. A `codex` whose arguments read empty or not at
/// all may be a shared host, so it proves nothing either.
fn claimant(table: &dyn ProcessTable, pid: u32) -> Option<PeerClaimant> {
    let parent_pid = table.info(pid)?.parent?;
    let parent = table.info(parent_pid)?;
    if is_codex_shared_host(&parent) {
        // The worker is the operator's own; another user's worker proves nothing.
        if table.real_uid(parent_pid)? != table.own_uid() {
            return None;
        }
        let start = table.start(parent_pid)?;
        return Some(PeerClaimant::SharedHost { parent_pid, start });
    }
    if !is_single_session_cli(&parent) {
        return None;
    }
    let cli_pid = stable_cli_pid_with(parent_pid, |pid| table.info(pid))?;
    let start = table.start(cli_pid)?;
    Some(PeerClaimant::Cli {
        parent_pid,
        cli_pid,
        start,
    })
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
