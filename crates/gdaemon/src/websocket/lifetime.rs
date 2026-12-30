//! How long an admitted public socket lives: no longer than the credential it was opened
//! with, in both transport forms.
//!
//! The front door names the credential at the upgrade. The connection proves it again before
//! its first frame, then every `key_recheck`, and at once when this process answered a
//! credential route. The first proof and one asked for by such a route are tried again every
//! `RETRY` until one is made. A proof that cannot be made is tolerated for `idle_timeout`.
//! The timing is the node channel's.

use std::fmt;
use std::future::{Future, pending};
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, Method, Request, Response};
use gobby_core::admission::Caller;
use gobby_core::api_key_format;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

use super::admission::{self, AUTHENTICATION_REQUIRED, Refused};
use super::subscriptions::EntryMode;
use super::transport::NativeWs;
use super::transport_support::close_frame;
use crate::front_door::FrontDoorState;
use crate::front_door::admission::browser::{
    BrowserTesting, BrowserTestingRegistry, CapabilityLiveness,
};
use crate::front_door::admission::cookie::{
    SessionCookieVerifier, class_a_candidate, session_cookie, token_hash,
};
use crate::front_door::auth::{KeyIdentity, KeyResolver, ResolvedKey};
use crate::nodes::channel::ChannelTiming;

/// Python's refusal close code for a browser socket without a credential.
pub(super) const AUTHENTICATION_CLOSE: u16 = 4401;
const UNPROVEN: &str = "Authentication unavailable";
const RETRY: Duration = Duration::from_secs(1);

/// What a connection keeps of its credential. It never leaves this process.
pub(super) struct Record {
    pub(super) digest: String,
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record").finish_non_exhaustive()
    }
}

/// The credential a public socket was opened with, and who answers for it.
pub(super) enum Credential {
    Key {
        record: Record,
        identity: KeyIdentity,
        resolver: Arc<dyn KeyResolver>,
    },
    Login {
        record: Record,
        user_id: String,
        verifier: Arc<SessionCookieVerifier>,
    },
    Confined {
        record: Record,
        registry: Arc<BrowserTestingRegistry>,
        liveness: Arc<dyn CapabilityLiveness>,
    },
}

/// One answer about a credential.
enum Standing {
    /// It holds, and ends by itself after `left` if it has an expiry.
    Good { left: Option<Duration> },
    /// It is gone, expired, or names another principal now.
    Gone,
}

/// No answer could be read. The cause stays out: it may quote what was looked up.
struct Unreadable;

impl Credential {
    /// The credential the front door admitted `request` with, or the refusal the leg-free
    /// form gives. No agent token is admitted here, so that caller is refused too.
    fn presented(
        state: &FrontDoorState,
        entry: EntryMode,
        request: &Request<Body>,
    ) -> Result<Self, Refused> {
        let caller = admission::decide(entry, request)?;
        let headers = request.headers();
        let credential = match caller {
            Caller::ApiKey { .. } => request
                .extensions()
                .get::<ResolvedKey>()
                .zip(key_digest(headers))
                .zip(state.auth.key_resolver())
                .map(|((ResolvedKey(identity), digest), resolver)| Self::Key {
                    record: Record { digest },
                    identity: identity.clone(),
                    resolver,
                }),
            Caller::Browser { user_id } => class_a_candidate(headers)
                .zip(state.session_cookies.clone())
                .map(|(token, verifier)| Self::Login {
                    record: Record {
                        digest: token_hash(&token),
                    },
                    user_id,
                    verifier,
                }),
            Caller::BrowserConfined(_) => match &state.browser_testing {
                BrowserTesting::Native { registry, liveness } => {
                    session_cookie(headers).map(|token| Self::Confined {
                        record: Record {
                            digest: token_hash(&token),
                        },
                        registry: Arc::clone(registry),
                        liveness: Arc::clone(liveness),
                    })
                }
                BrowserTesting::Python => None,
            },
            _ => None,
        };
        credential.ok_or_else(|| admission::unproven(entry))
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Key { .. } => "API key",
            Self::Login { .. } => "login",
            Self::Confined { .. } => "confined login",
        }
    }

    async fn standing(&self) -> Result<Standing, Unreadable> {
        match self {
            Self::Key {
                record,
                identity,
                resolver,
            } => {
                let found = resolver.resolve(&record.digest).await;
                Ok(match found.map_err(|_| Unreadable)? {
                    Some(found) if found == *identity => Standing::Good { left: None },
                    _ => Standing::Gone,
                })
            }
            Self::Login {
                record,
                user_id,
                verifier,
            } => {
                let found = verifier.remaining_for_hash(&record.digest).await;
                Ok(match found.map_err(|_| Unreadable)? {
                    Some((user, left)) if user == *user_id => Standing::Good { left: Some(left) },
                    _ => Standing::Gone,
                })
            }
            Self::Confined {
                record,
                registry,
                liveness,
            } => {
                let Some((session, left)) = registry.remaining_for_hash(&record.digest) else {
                    return Ok(Standing::Gone);
                };
                let live = liveness.try_is_live(&session.claims).await;
                Ok(if live.map_err(|_| Unreadable)? {
                    Standing::Good { left: Some(left) }
                } else {
                    Standing::Gone
                })
            }
        }
    }
}

/// The digest of the bearer the front door resolved a key from.
fn key_digest(headers: &HeaderMap) -> Option<String> {
    let (_, bearer) = headers.get(AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    api_key_format::parse(bearer.trim()).map(api_key_format::hash)
}

/// Why a socket ended before its peer left.
#[derive(Clone, Copy)]
pub(super) enum End {
    /// The credential is gone.
    Gone,
    /// Nothing proved the credential for the whole tolerated time. The client may retry.
    Unproven,
}

impl End {
    pub(super) fn close(self) -> (CloseCode, &'static str) {
        match self {
            Self::Gone => (
                CloseCode::from(AUTHENTICATION_CLOSE),
                AUTHENTICATION_REQUIRED,
            ),
            Self::Unproven => (CloseCode::Again, UNPROVEN),
        }
    }

    pub(super) fn frame(self) -> CloseFrame {
        let (code, reason) = self.close();
        close_frame(code, reason)
    }
}

/// The watch over one connection's credential.
pub(crate) struct Lifetime {
    credential: Credential,
    timing: ChannelTiming,
    /// Subscribed before the first proof, so no change falls between the two.
    changed: watch::Receiver<()>,
}

impl Lifetime {
    pub(super) fn new(
        credential: Credential,
        timing: ChannelTiming,
        changed: watch::Receiver<()>,
    ) -> Self {
        Self {
            credential,
            timing,
            changed,
        }
    }

    /// Drives `work` while the credential holds. `work` starts after the first proof, and it
    /// is dropped before the end is returned, so nothing it would have done follows. Only an
    /// upgrade that did not come through a front door has no `lifetime`.
    pub(super) async fn guard(lifetime: Option<Self>, work: impl Future) -> Option<End> {
        Self::run(lifetime, false, work).await.err()
    }

    /// HTTP streams require a standing proof before their work or first event.
    pub(crate) async fn proven<T>(self, work: impl Future<Output = T>) -> Option<T> {
        Self::run(Some(self), true, work).await.ok()
    }

    async fn run<T>(
        lifetime: Option<Self>,
        require_proof: bool,
        work: impl Future<Output = T>,
    ) -> Result<T, End> {
        let Some(Self {
            credential,
            timing,
            mut changed,
        }) = lifetime
        else {
            return Ok(work.await);
        };
        let mut work = pin!(work);
        let mut ready = false;
        // Time from admission until a standing proof succeeds.
        let mut proven = Instant::now();
        let mut expiry = None;
        // A failed proof does not wait for the period while this is set.
        let mut owed = true;
        loop {
            let proof = tokio::select! {
                biased;
                () = until(expiry) => return Err(End::Gone),
                proof = timeout(timing.recheck_deadline, credential.standing()) => proof,
                () = sleep_until(proven + timing.idle_timeout) => return Err(End::Unproven),
                result = &mut work, if ready && !require_proof => return Ok(result),
            };
            ready = !require_proof;
            match proof {
                Ok(Ok(Standing::Good { left })) => {
                    proven = Instant::now();
                    expiry = left.map(|left| proven + left);
                    owed = false;
                    ready = true;
                }
                Ok(Ok(Standing::Gone)) => return Err(End::Gone),
                Ok(Err(Unreadable)) => tracing::warn!(
                    credential = credential.kind(),
                    "public socket credential check failed; the socket stays open for now"
                ),
                Err(_) => tracing::warn!(
                    credential = credential.kind(),
                    "public socket credential check timed out; the socket stays open for now"
                ),
            }
            owed |= !ready;
            let pause = if owed {
                RETRY.min(timing.key_recheck)
            } else {
                timing.key_recheck
            };
            tokio::select! {
                biased;
                () = until(expiry) => return Err(End::Gone),
                () = sleep_until(proven + timing.idle_timeout) => return Err(End::Unproven),
                () = signalled(&mut changed) => owed = true,
                () = tokio::time::sleep(pause) => {}
                result = &mut work, if ready => return Ok(result),
            }
        }
    }
}

async fn until(instant: Option<Instant>) {
    match instant {
        Some(instant) => sleep_until(instant).await,
        None => pending().await,
    }
}

async fn signalled(changed: &mut watch::Receiver<()>) {
    if changed.changed().await.is_err() {
        pending().await
    }
}

/// Whether a request may end a credential: any write under `/api/auth/`.
pub(crate) fn changes_credentials(method: &Method, path: &str) -> bool {
    !method.is_safe() && path.starts_with("/api/auth/")
}

impl NativeWs {
    /// Recheck the credential carried by an admitted HTTP stream using socket timing.
    pub(crate) fn http_lifetime(
        &self,
        state: &FrontDoorState,
        request: &Request<Body>,
    ) -> Option<Lifetime> {
        self.lifetime(Credential::presented(state, EntryMode::Browser, request).ok())
    }

    /// Admits one public upgrade the front door routed here, for as long as the credential
    /// it presented holds.
    pub(crate) async fn accept_from(
        &self,
        state: &FrontDoorState,
        request: Request<Body>,
        entry: EntryMode,
        peer: SocketAddr,
    ) -> Response<Body> {
        let credential = Credential::presented(state, entry, &request).map(Some);
        self.admit(request, entry, peer, state.backend_state, credential)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::Record;

    #[test]
    fn debug_output_holds_no_digest() {
        let record = Record {
            digest: "fixture-digest".into(),
        };
        let text = format!("{record:?} {record:#?}");
        assert!(!text.contains("fixture-digest"));
    }
}
