//! The authority one gateway call carries from the point it is created to every effect
//! that reads it.
//!
//! An [`EffectAuthority`] is created once per call: from the credential the front door
//! verified on the inbound request (and, for an agent credential, the machine row its
//! verified machine names), or from daemon-owned execution. It is never built from a
//! header, a body field or a tool argument.
//!
//! An [`AuthorizedScope`] pairs that authority with the session and project the call was
//! authorized for. Dispatch, completion and the lease latch all read the same value.
//!
//! No struct literal builds a scope outside this crate:
//!
//! ```compile_fail,E0451
//! use gobby_core::admission::Caller;
//! use gobby_daemon::mcp::authority::{AuthorizedScope, DaemonOwnedAuthority, EffectAuthority};
//!
//! let authority = EffectAuthority::daemon_owned(
//!     DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(None, None, None)).unwrap(),
//! );
//! let _scope = AuthorizedScope {
//!     authority,
//!     session_id: None,
//!     project_id: None,
//!     dispatch_project_id: None,
//! };
//! ```
//!
//! The public path builds the authority the same way:
//!
//! ```no_run
//! use gobby_core::admission::Caller;
//! use gobby_daemon::mcp::authority::{DaemonOwnedAuthority, EffectAuthority};
//!
//! let _authority = EffectAuthority::daemon_owned(
//!     DaemonOwnedAuthority::from_caller(&Caller::daemon_owned(None, None, None)).unwrap(),
//! );
//! ```
//!
//! No field of a scope is read directly:
//!
//! ```compile_fail,E0616
//! use gobby_daemon::mcp::authority::AuthorizedScope;
//!
//! fn session(scope: &AuthorizedScope) -> Option<String> {
//!     scope.session_id.clone()
//! }
//! ```
//!
//! Its accessor reads it:
//!
//! ```no_run
//! use gobby_daemon::mcp::authority::AuthorizedScope;
//!
//! fn session(scope: &AuthorizedScope) -> Option<&str> {
//!     scope.session_id()
//! }
//! ```
//!
//! No authority kind is built directly:
//!
//! ```compile_fail
//! use gobby_daemon::mcp::authority::EffectAuthority;
//!
//! let _authority = EffectAuthority::ApiKey {
//!     scope_user_id: "user".to_owned(),
//! };
//! ```

use axum::http::request::Parts;
use gobby_core::admission::{Caller, LauncherScope};
use gobby_core::postgres_pool::Pool;
use serde_json::Value as Json;

/// The authority of one call. Unsealed until its constructors land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectAuthority {
    /// A resolved API key.
    ApiKey {
        /// The worker database-scope user: the key's user.
        scope_user_id: String,
    },
    /// A class A browser session.
    Browser {
        /// The worker database-scope user: the signed-in user.
        scope_user_id: String,
    },
    /// An agent or session bearer.
    Agent {
        /// The session the credential is bound to.
        session_id: String,
        /// The agent run the credential belongs to, if any.
        agent_run_id: Option<String>,
        /// The credential's project.
        project_id: String,
        /// The machine the credential was minted on.
        machine_id: String,
        /// The owner of that machine, when its row exists.
        scope_user_id: Option<String>,
    },
    /// Execution the daemon owns.
    DaemonOwned(DaemonOwnedAuthority),
}

/// The authority of daemon-owned execution: its pipeline execution and the caller scope it
/// inherited from the request that launched it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonOwnedAuthority {
    pipeline_execution_id: Option<String>,
    launcher: LauncherScope,
}

/// Why a request yields no authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorityError {
    /// The request carries no verified credential an authority is built from.
    Missing,
    /// The credential has no outbound form, so its request is relayed whole.
    NoOutboundForm,
}

/// The kind of an [`EffectAuthority`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorityClass {
    /// A resolved API key.
    ApiKey,
    /// A class A browser session.
    Browser,
    /// An agent or session bearer.
    Agent,
    /// Execution the daemon owns.
    DaemonOwned,
}

impl EffectAuthority {
    /// The authority of the request `parts`, from the credential the front door verified.
    pub async fn from_verified(
        _parts: &Parts,
        _db: &Pool,
    ) -> Result<EffectAuthority, AuthorityError> {
        Err(AuthorityError::Missing)
    }

    /// The authority of daemon-owned execution.
    pub fn daemon_owned(authority: DaemonOwnedAuthority) -> EffectAuthority {
        EffectAuthority::DaemonOwned(authority)
    }

    /// The authority's kind.
    pub fn class(&self) -> AuthorityClass {
        AuthorityClass::ApiKey
    }

    /// The authority's wire object.
    pub fn to_wire(&self) -> Json {
        Json::Null
    }
}

impl DaemonOwnedAuthority {
    /// The authority of a daemon-owned `caller`, or `None` for any other caller.
    pub fn from_caller(_caller: &Caller) -> Option<DaemonOwnedAuthority> {
        None
    }

    /// The authority's wire object.
    pub fn to_wire(&self) -> Json {
        Json::Null
    }
}

/// The owner of the machine `machine_id` names, or `None` for a missing row or a failed
/// lookup.
pub async fn machine_owner(_db: &Pool, _machine_id: &str) -> Option<String> {
    None
}

/// The session the credential of `caller` is bound to, if it carries one.
pub fn bound_session(_caller: &Caller) -> Option<&str> {
    None
}

/// The user the credential of `caller` was verified for, if it carries one.
pub fn verified_user_id(_caller: &Caller) -> Option<&str> {
    None
}

/// An authority with the session and project its call was authorized for. Unsealed until
/// its constructor lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedScope {
    /// The call's authority.
    pub authority: EffectAuthority,
    /// The authorized session.
    pub session_id: Option<String>,
    /// The authorized project.
    pub project_id: Option<String>,
    /// The project the dispatch runs in.
    pub dispatch_project_id: Option<String>,
}

/// The session and project a dispatch reported it ran with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchedPair<'a> {
    /// The effective session.
    pub session_id: Option<&'a str>,
    /// The dispatch project.
    pub project_id: Option<&'a str>,
}

/// A dispatch ran with a pair other than the authorized one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeMismatch;

impl AuthorizedScope {
    /// The scope of one authorized call.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "first caller in the preflight commit")
    )]
    pub(crate) fn new(
        authority: EffectAuthority,
        session_id: Option<String>,
        project_id: Option<String>,
        dispatch_project_id: Option<String>,
    ) -> AuthorizedScope {
        AuthorizedScope {
            authority,
            session_id,
            project_id,
            dispatch_project_id,
        }
    }

    /// The call's authority.
    pub fn authority(&self) -> &EffectAuthority {
        &self.authority
    }

    /// The authorized session.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// The authorized project.
    pub fn project_id(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    /// The project the dispatch runs in.
    pub fn dispatch_project_id(&self) -> Option<&str> {
        self.dispatch_project_id.as_deref()
    }

    /// Whether `dispatched` is the authorized session and dispatch project.
    pub fn check_dispatched(&self, _dispatched: &DispatchedPair<'_>) -> Result<(), ScopeMismatch> {
        Err(ScopeMismatch)
    }
}

#[cfg(test)]
#[path = "authority/tests.rs"]
mod tests;
