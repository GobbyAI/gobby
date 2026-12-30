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
//! No authority is built directly from one of its kinds:
//!
//! ```compile_fail,E0603
//! use gobby_daemon::mcp::authority::{EffectAuthority, Kind};
//!
//! let _authority = EffectAuthority(Kind::ApiKey {
//!     scope_user_id: "user".to_owned(),
//! });
//! ```

use axum::http::request::Parts;
use gobby_core::admission::{self, Admission, Caller, LauncherScope};
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_core::family::websocket::WsConnection;
use gobby_core::mcp::ToolCaller;
use gobby_core::postgres_pool::Pool;
use gobby_workflows::engine::driver::SessionBinding;
use serde_json::{Value as Json, json};
use uuid::Uuid;

use crate::front_door::internal_call::VerifiedCredential;

/// The authority of one call. Only [`EffectAuthority::from_verified`],
/// [`EffectAuthority::from_socket`], [`EffectAuthority::daemon_owned`] and
/// [`EffectAuthority::hook_session`] build one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectAuthority(Kind);

/// The authority kinds, private so no caller builds one from loose fields.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// A resolved API key, with the key's user as the worker database-scope user.
    ApiKey { scope_user_id: String },
    /// A class A browser session, with the signed-in user as the database-scope user.
    Browser { scope_user_id: String },
    /// An agent or session bearer: its claims, and the owner of the machine they name
    /// when that machine's row exists.
    Agent {
        session_id: String,
        agent_run_id: Option<String>,
        project_id: String,
        machine_id: String,
        scope_user_id: Option<String>,
        /// Whether the claims' token kind is `session`. A managed token naming only its
        /// execution is an agent token.
        session_token: bool,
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
    /// The authority of the request `parts`, from the caller admission verified and the
    /// credential it attached beside it. An agent credential's database-scope user is the
    /// owner of the machine its claims name, read from `db`.
    pub async fn from_verified(
        parts: &Parts,
        db: &Pool,
    ) -> Result<EffectAuthority, AuthorityError> {
        let Admission::Admitted(caller) = admission::of(parts) else {
            return Err(AuthorityError::Missing);
        };
        let verified = parts.extensions.get::<VerifiedCredential>().is_some();
        let kind = match caller {
            Caller::BreakGlass | Caller::BrowserConfined(_) => {
                return Err(AuthorityError::NoOutboundForm);
            }
            // A renewal bearer and a runtime grant are admitted only on the runtime handshake
            // and the grant routes, and carry no MCP authority.
            Caller::Internal { .. }
            | Caller::DaemonOwned { .. }
            | Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_) => {
                return Err(AuthorityError::Missing);
            }
            _ if !verified => return Err(AuthorityError::Missing),
            Caller::ApiKey { user_id, .. } => Kind::ApiKey {
                scope_user_id: user_id.clone(),
            },
            Caller::Browser { user_id } => Kind::Browser {
                scope_user_id: user_id.clone(),
            },
            Caller::Agent(claims) => Kind::Agent {
                session_id: claims.session_id.clone(),
                agent_run_id: claims.agent_run_id.clone(),
                project_id: claims.project_id.clone(),
                machine_id: claims.machine_id.clone(),
                scope_user_id: machine_owner(db, &claims.machine_id).await,
                session_token: claims.kind == SESSION_TOKEN_KIND,
            },
        };
        Ok(EffectAuthority(kind))
    }

    /// The authority of a call on the admitted socket `connection`, from the caller verified
    /// at its upgrade. Only an API key and an unconfined browser session have one.
    pub(super) fn from_socket(connection: &WsConnection) -> Option<EffectAuthority> {
        let kind = match &connection.caller {
            Caller::ApiKey { user_id, .. } => Kind::ApiKey {
                scope_user_id: user_id.clone(),
            },
            Caller::Browser { user_id } => Kind::Browser {
                scope_user_id: user_id.clone(),
            },
            Caller::BreakGlass
            | Caller::BrowserConfined(_)
            | Caller::Agent(_)
            | Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. } => return None,
        };
        Some(EffectAuthority(kind))
    }

    /// The authority of daemon-owned execution.
    pub fn daemon_owned(authority: DaemonOwnedAuthority) -> EffectAuthority {
        EffectAuthority(Kind::DaemonOwned(authority))
    }

    /// The authority of the session a hook is bound to, read from its stored row: agent class
    /// when the row names a run, session class otherwise. `None` when the row is no longer in
    /// the bound project and machine, its machine has no owner, or the read fails.
    pub(super) async fn hook_session(
        db: &Pool,
        session: &SessionBinding,
    ) -> Option<EffectAuthority> {
        let client = db.get().await.ok()?;
        let row = client
            .query_opt(
                "SELECT s.agent_run_id, m.owner_user_id
                 FROM sessions s JOIN machines m ON m.id = s.machine_id
                 WHERE s.id = $1 AND s.project_id = $2 AND s.machine_id = $3",
                &[
                    &session.session_id,
                    &session.project_id,
                    &session.machine_id,
                ],
            )
            .await
            .ok()??;
        let run: Option<Uuid> = row.try_get(0).ok()?;
        let owner: Option<Uuid> = row.try_get(1).ok()?;
        Some(EffectAuthority(Kind::Agent {
            session_id: session.session_id.to_string(),
            agent_run_id: run.map(|run| run.to_string()),
            project_id: session.project_id.to_string(),
            machine_id: session.machine_id.to_string(),
            scope_user_id: Some(owner?.to_string()),
            session_token: run.is_none(),
        }))
    }

    /// The authority's kind.
    pub fn class(&self) -> AuthorityClass {
        match &self.0 {
            Kind::ApiKey { .. } => AuthorityClass::ApiKey,
            Kind::Browser { .. } => AuthorityClass::Browser,
            Kind::Agent { .. } => AuthorityClass::Agent,
            Kind::DaemonOwned(_) => AuthorityClass::DaemonOwned,
        }
    }

    /// Whether this is an agent or session bearer whose verified claims name exactly this
    /// session, project and machine. Claims that do not parse as ids match nothing.
    pub(crate) fn binds(&self, session: Uuid, project: Uuid, machine: Uuid) -> bool {
        let Kind::Agent {
            session_id,
            project_id,
            machine_id,
            ..
        } = &self.0
        else {
            return false;
        };
        let is = |claim: &str, id: Uuid| Uuid::parse_str(claim).is_ok_and(|claim| claim == id);
        is(session_id, session) && is(project_id, project) && is(machine_id, machine)
    }

    /// The agent run the verified claims name, if any.
    pub(crate) fn claimed_run(&self) -> Option<&str> {
        match &self.0 {
            Kind::Agent { agent_run_id, .. } => agent_run_id.as_deref(),
            Kind::ApiKey { .. } | Kind::Browser { .. } | Kind::DaemonOwned(_) => None,
        }
    }

    /// Whether this agent bearer speaks for the stored `(session, project, machine)` row as
    /// its run's recorded successor, after a `/clear` gave the run a new session while the
    /// pane kept its token. Consulted only where [`EffectAuthority::binds`] fails.
    ///
    /// Python's rule (`clear_run_lineage.py:8-28`, applied by `mcp_policy.py:197-214`): the
    /// run named by the verified claims is pending or running, its child is `session`, and
    /// the child names the run back in the claims' project, which is also `dispatch_project`.
    /// The run, the child and the claims share one machine, a check Python does not make. A
    /// session token or claims without a run never take this path, and a failed read refuses.
    pub(crate) async fn binds_run_successor(
        &self,
        db: &Pool,
        (session, project, machine): (Uuid, Uuid, Uuid),
        dispatch_project: Uuid,
    ) -> bool {
        let Kind::Agent {
            agent_run_id: Some(run),
            project_id,
            machine_id,
            session_token: false,
            ..
        } = &self.0
        else {
            return false;
        };
        let (Ok(run), Ok(claimed_project), Ok(claimed_machine)) = (
            Uuid::parse_str(run),
            Uuid::parse_str(project_id),
            Uuid::parse_str(machine_id),
        ) else {
            return false;
        };
        if claimed_project != project
            || claimed_project != dispatch_project
            || claimed_machine != machine
        {
            return false;
        }
        matches!(
            gobby_core::session_lineage::live_run_child(db, run, project, Some(machine)).await,
            Ok(Some(child)) if child == session
        )
    }

    /// The daemon-owned authority this is, if it is one.
    pub fn daemon_owned_authority(&self) -> Option<&DaemonOwnedAuthority> {
        match &self.0 {
            Kind::DaemonOwned(authority) => Some(authority),
            Kind::ApiKey { .. } | Kind::Browser { .. } | Kind::Agent { .. } => None,
        }
    }

    /// The machine bound to the verified session or agent credential.
    pub(super) fn verified_machine(&self) -> Option<String> {
        match &self.0 {
            Kind::Agent { machine_id, .. } => Some(machine_id.clone()),
            _ => None,
        }
    }

    /// The verified caller a Native handler running under this authority is given.
    pub fn tool_caller(&self) -> ToolCaller {
        match &self.0 {
            Kind::ApiKey { scope_user_id } => ToolCaller::ApiKey {
                user_id: scope_user_id.clone(),
            },
            Kind::Browser { scope_user_id } => ToolCaller::Browser {
                user_id: scope_user_id.clone(),
            },
            Kind::Agent {
                session_id,
                project_id,
                scope_user_id,
                session_token: true,
                ..
            } => ToolCaller::Session {
                session_id: session_id.clone(),
                user_id: scope_user_id.clone(),
                project_id: project_id.clone(),
            },
            Kind::Agent {
                session_id,
                agent_run_id,
                project_id,
                scope_user_id,
                ..
            } => ToolCaller::Agent {
                session_id: session_id.clone(),
                user_id: scope_user_id.clone(),
                project_id: project_id.clone(),
                agent_run_id: agent_run_id.clone(),
            },
            Kind::DaemonOwned(authority) => ToolCaller::DaemonOwned {
                launcher: authority.launcher.clone(),
            },
        }
    }

    /// The authority's wire object.
    pub fn to_wire(&self) -> Json {
        match &self.0 {
            Kind::ApiKey { scope_user_id } => {
                json!({"class": "api_key", "scope_user_id": scope_user_id})
            }
            Kind::Browser { scope_user_id } => {
                json!({"class": "browser", "scope_user_id": scope_user_id})
            }
            Kind::Agent {
                session_id,
                agent_run_id,
                project_id,
                machine_id,
                scope_user_id,
                session_token: _,
            } => json!({
                "class": "agent",
                "session_id": session_id,
                "agent_run_id": agent_run_id,
                "project_id": project_id,
                "machine_id": machine_id,
                "scope_user_id": scope_user_id,
            }),
            Kind::DaemonOwned(authority) => authority.to_wire(),
        }
    }
}

impl DaemonOwnedAuthority {
    /// The authority of a daemon-owned `caller`, or `None` for any other caller.
    pub fn from_caller(caller: &Caller) -> Option<DaemonOwnedAuthority> {
        match caller {
            Caller::DaemonOwned {
                pipeline_execution_id,
                launcher,
            } => Some(DaemonOwnedAuthority {
                pipeline_execution_id: pipeline_execution_id.clone(),
                launcher: launcher.clone(),
            }),
            Caller::ApiKey { .. }
            | Caller::BreakGlass
            | Caller::Browser { .. }
            | Caller::BrowserConfined(_)
            | Caller::Agent(_)
            | Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. } => None,
        }
    }

    /// The authority's wire object.
    pub fn to_wire(&self) -> Json {
        let (bound, user_id) = match &self.launcher {
            // The run fact never reaches the wire: a wire that carried it would be a way to
            // construct one.
            LauncherScope::Unbound { .. } => (false, None),
            LauncherScope::Bound { user_id, .. } => (true, user_id.as_deref()),
        };
        json!({
            "class": "daemon_owned",
            "pipeline_execution_id": self.pipeline_execution_id,
            "launcher_bound": bound,
            "launcher_user_id": user_id,
        })
    }
}

/// The owner of the machine `machine_id` names, or `None` for an id that is not a UUID, a
/// missing row or a failed lookup.
pub async fn machine_owner(db: &Pool, machine_id: &str) -> Option<String> {
    let id = Uuid::parse_str(machine_id).ok()?;
    let client = db.get().await.ok()?;
    let row = client
        .query_opt("SELECT owner_user_id FROM machines WHERE id = $1", &[&id])
        .await
        .ok()??;
    let owner: Option<Uuid> = row.try_get(0).ok()?;
    owner.map(|owner| owner.to_string())
}

/// The session the credential of `caller` is bound to: an agent or session bearer's.
pub fn bound_session(caller: &Caller) -> Option<&str> {
    match caller {
        Caller::Agent(claims) => Some(claims.session_id.as_str()),
        Caller::ApiKey { .. }
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_)
        | Caller::BreakGlass
        | Caller::Browser { .. }
        | Caller::BrowserConfined(_)
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. } => None,
    }
}

/// The user the credential of `caller` was verified for: an API key's, or a browser
/// session's, confined or not.
pub fn verified_user_id(caller: &Caller) -> Option<&str> {
    match caller {
        Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => Some(user_id.as_str()),
        Caller::BrowserConfined(confinement) => Some(confinement.user_id.as_str()),
        Caller::BreakGlass
        | Caller::Agent(_)
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_)
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. } => None,
    }
}

/// An authority with the session and project its call was authorized for. Only this
/// crate builds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedScope {
    authority: EffectAuthority,
    session_id: Option<String>,
    project_id: Option<String>,
    dispatch_project_id: Option<String>,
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

    /// Whether `dispatched` is exactly the authorized session and dispatch project. An
    /// absent id and an empty one are the same id.
    pub fn check_dispatched(&self, dispatched: &DispatchedPair<'_>) -> Result<(), ScopeMismatch> {
        fn present(id: Option<&str>) -> Option<&str> {
            id.filter(|id| !id.is_empty())
        }
        if present(dispatched.session_id) == present(self.session_id())
            && present(dispatched.project_id) == present(self.dispatch_project_id())
        {
            Ok(())
        } else {
            Err(ScopeMismatch)
        }
    }
}

#[cfg(test)]
#[path = "authority/tests.rs"]
mod tests;
