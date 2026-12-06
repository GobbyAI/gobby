//! The verified socket peer and credential issuer facts the front door attaches after
//! admission.
//!
//! The issuer is decided at once from the verified admission. The peer is attached as a
//! pending observation of the accepted socket's endpoints, which the OS is asked about
//! only when a consumer reads it, so traffic that never asks pays no process scan.
#![allow(
    dead_code,
    reason = "absent-facts stub: the resolver and the issuer are wired by the following green"
)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::Request;
use gobby_core::admission::{
    Caller, PendingSocketPeer, ProcessStart, SocketPeerProbe, VerifiedCredentialIssuer,
    VerifiedSocketPeer,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::process_identity::ProcessInfo;

/// The accepted connection, oriented from the client: `client` is the peer's endpoint and
/// `server` is the daemon's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AcceptedTuple {
    pub(crate) client: SocketAddr,
    pub(crate) server: SocketAddr,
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
    fn socket_owners(&self, _tuple: AcceptedTuple) -> Option<Vec<u32>> {
        None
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
}

/// The accepted tuple when both endpoints are loopback in one address family, after
/// canonicalizing an IPv4-mapped IPv6 address; otherwise `None`.
pub(crate) fn local_tuple(_peer: SocketAddr, _local: SocketAddr) -> Option<AcceptedTuple> {
    None
}

/// The one live owner of `tuple`'s client socket, with its claimant, or `None` when the
/// table misses, refuses, finds more than one owner, or reads a different owner or start
/// on the second look.
pub(crate) fn resolve(
    _table: &dyn ProcessTable,
    _tuple: AcceptedTuple,
) -> Option<VerifiedSocketPeer> {
    None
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
pub(crate) fn owner_machine(_caller: &Caller) -> Option<&str> {
    None
}

/// The issuer of a verified credential. `owner` is the machine owner looked up for
/// [`owner_machine`]; a missing owner and a failed lookup are both `None`.
pub(crate) fn issuer(
    _caller: &Caller,
    _verified: bool,
    _owner: Option<String>,
) -> Option<VerifiedCredentialIssuer> {
    None
}

/// Replace both facts on `request` after its admission, which its extensions hold with
/// its verified credential: the OS is read through `table` and machine owners through
/// `pool`. The whole request is in hand, and only the admission, the credential and the
/// accepted socket's endpoints the door observed are read; no header or body is.
pub(crate) async fn attach_facts<B>(
    _table: Arc<dyn ProcessTable>,
    _pool: Option<Arc<Pool>>,
    request: &mut Request<B>,
) {
    let extensions = request.extensions_mut();
    extensions.remove::<VerifiedCredentialIssuer>();
    extensions.remove::<PendingSocketPeer>();
}

#[cfg(test)]
#[path = "peer_identity/tests.rs"]
mod tests;
