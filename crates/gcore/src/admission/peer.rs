//! Verified process facts about a request: the process behind its accepted socket and
//! the issuer of its credential.
//!
//! The front door alone produces both, from the OS socket observation and the verified
//! credential. Neither is ever read from a header, a body field or a tool argument, and
//! neither has a wire form. A consumer that would act on ownership treats an absent fact
//! as no proof.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};

use axum::http::request::Parts;

/// A process's exact start identity, as the OS reports it, in microseconds since the
/// Unix epoch. Two observations of one live process compare equal; a reused PID does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProcessStart {
    unix_micros: i64,
}

impl ProcessStart {
    /// The start the OS reported, in microseconds since the Unix epoch.
    pub fn from_unix_micros(unix_micros: i64) -> Self {
        Self { unix_micros }
    }

    /// Microseconds since the Unix epoch.
    pub fn unix_micros(&self) -> i64 {
        self.unix_micros
    }

    /// Seconds since the Unix epoch, the unit legacy process rows store. Only a legacy
    /// row comparison uses this; native identity compares [`ProcessStart`] exactly.
    pub fn legacy_seconds(&self) -> f64 {
        self.unix_micros as f64 / 1_000_000.0
    }
}

/// The CLI a socket's process proves through its parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerClaimant {
    /// The parent, or the stable CLI above it, owns the seat.
    Cli {
        /// The socket process's parent.
        parent_pid: u32,
        /// The CLI that outlives session boundaries: the parent, or its own parent when
        /// the parent is a replaceable backend of it.
        cli_pid: u32,
        /// The CLI's start identity.
        start: ProcessStart,
    },
    /// The parent is a shared app-server host running as this daemon's user, so no CLI
    /// names one seat.
    SharedHost {
        /// The host's pid, the socket process's parent.
        parent_pid: u32,
        /// The host's start identity.
        start: ProcessStart,
    },
}

/// The one live local process that owns a request's accepted loopback socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedSocketPeer {
    pid: u32,
    start: ProcessStart,
    claimant: Option<PeerClaimant>,
}

impl VerifiedSocketPeer {
    /// A peer the socket observation proved.
    pub fn new(pid: u32, start: ProcessStart, claimant: Option<PeerClaimant>) -> Self {
        Self {
            pid,
            start,
            claimant,
        }
    }

    /// The pid that owns the socket.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The socket owner's start identity.
    pub fn start(&self) -> ProcessStart {
        self.start
    }

    /// The CLI the parent proves, or `None` when the parent is missing, cannot be
    /// inspected, or is a shared host of another user.
    pub fn claimant(&self) -> Option<&PeerClaimant> {
        self.claimant.as_ref()
    }
}

/// Who stands behind a verified credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedCredentialIssuer {
    /// An API key, issued under its user's machine-owner authority.
    MachineOwner {
        /// The key's user.
        user_id: String,
    },
    /// A session or agent bearer, minted for this session on a machine with a known owner.
    MintingSession {
        /// The session the bearer was minted for.
        session_id: String,
    },
}

/// The blocking observation that proves a socket's peer, run at most once per request.
pub trait SocketPeerProbe: Send + Sync {
    /// The proved peer, or `None` for any miss, refusal, ambiguity or instability.
    fn probe(&self) -> Option<VerifiedSocketPeer>;
}

/// The peer observation the front door attaches to an admitted loopback request. Nothing
/// is observed until a consumer asks, so a request that never asks costs no OS scan.
#[derive(Clone)]
pub struct PendingSocketPeer {
    probe: Arc<dyn SocketPeerProbe>,
    proved: Arc<OnceLock<Option<VerifiedSocketPeer>>>,
}

impl PendingSocketPeer {
    /// An observation that `probe` answers on first use.
    pub fn new(probe: Arc<dyn SocketPeerProbe>) -> Self {
        Self {
            probe,
            proved: Arc::new(OnceLock::new()),
        }
    }
}

impl fmt::Debug for PendingSocketPeer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingSocketPeer")
            .field("proved", &self.proved.get())
            .finish_non_exhaustive()
    }
}

/// The process behind the request's accepted socket, or `None` when the front door
/// attached no observation or the observation proved nothing. The observation runs at
/// most once per request, on a blocking thread that records its answer even when the
/// asking caller is cancelled; concurrent and later callers wait for that one answer. A
/// panicking probe proves nothing and is not retried.
pub async fn verified_socket_peer(parts: &Parts) -> Option<VerifiedSocketPeer> {
    let pending = parts.extensions.get::<PendingSocketPeer>()?;
    if let Some(proved) = pending.proved.get() {
        return proved.clone();
    }
    let pending = pending.clone();
    tokio::task::spawn_blocking(move || {
        pending
            .proved
            .get_or_init(|| {
                catch_unwind(AssertUnwindSafe(|| pending.probe.probe())).unwrap_or(None)
            })
            .clone()
    })
    .await
    .ok()
    .flatten()
}

/// The issuer of the request's verified credential, or `None` when no credential was
/// verified or it has no issuer.
pub fn verified_credential_issuer(parts: &Parts) -> Option<&VerifiedCredentialIssuer> {
    parts.extensions.get::<VerifiedCredentialIssuer>()
}
