//! The dormant chat history and WebSocket route family.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::{FromRef, Request};
use axum::http::Method;
use axum::http::request::Parts;
use axum::routing::any;
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::{DatastoreMode, read_files_home_view_at};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::websocket::WsFamilyPorts;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_projects::attachments::namespace::AttachmentNamespace;
use gobby_projects::files_owner::FilesOwner;

use crate::admission::NodeHistoryDelete;
use crate::cleanup::HistoryDeleteLocks;
use crate::routes::{self, HistoryPath};
use crate::ws_heartbeat::ChatRuntime;

/// Who answers a project-confined browser caller on the history routes. Python keeps
/// that caller until the confined-history ruling is approved; `NativeRefusal` is the
/// isolated fixture of the approved shape.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConfinedHistory {
    #[default]
    PythonOwned,
    NativeRefusal,
}

/// The process's handles, taken from the family context when the family starts.
pub(crate) struct Services {
    pub(crate) pool: Option<Arc<Pool>>,
    pub(crate) namespace: AttachmentNamespace,
    pub(crate) confined: ConfinedHistory,
    pub(crate) datastore: Option<DatastoreMode>,
    pub(crate) files_owner: Option<Arc<dyn FilesOwner>>,
    pub(crate) history_delete_locks: HistoryDeleteLocks,
    /// The attachment root bootstrap.yaml names. Without one a DELETE skips attachment
    /// cleanup, as Python's `get_files_home()` returning `None` does.
    pub(crate) files_home: Option<PathBuf>,
}

/// How the family treats one admitted request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Access {
    Serve,
    /// The shared not-found, with no database or owner hop.
    Refuse,
    /// Not claimed: Python answers.
    Python,
}

pub struct ChatFamily {
    services: &'static OnceLock<Services>,
}

static SERVICES: OnceLock<Services> = OnceLock::new();
pub static CHAT: ChatFamily = ChatFamily {
    services: &SERVICES,
};

impl ChatFamily {
    /// Select the node's history route before the daemon verifies the caller's bearer.
    pub fn node_history_delete<'a>(
        &self,
        peer: IpAddr,
        request: &'a Request,
    ) -> Option<NodeHistoryDelete<'a>> {
        NodeHistoryDelete::candidate(peer, request)
    }

    pub(crate) fn services(&self) -> Option<&Services> {
        self.services.get()
    }

    /// The access the family grants this request. DELETE stays with Python if the family
    /// has yet to start or the datastore mode could not be determined.
    pub(crate) fn access(&self, parts: &Parts) -> Access {
        let Some(services) = self.services() else {
            return Access::Python;
        };
        if parts.method == Method::DELETE && services.datastore.is_none() {
            return Access::Python;
        }
        let Some(Admission::Admitted(caller)) = parts.extensions.get::<Admission>() else {
            return Access::Python;
        };
        match caller {
            Caller::ApiKey { .. }
            | Caller::BreakGlass
            | Caller::Browser { .. }
            | Caller::Agent(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. } => Access::Serve,
            Caller::BrowserConfined(_) => match services.confined {
                ConfinedHistory::PythonOwned => Access::Python,
                ConfinedHistory::NativeRefusal => Access::Refuse,
            },
            // A renewal bearer is admitted only on the runtime handshake and carries no
            // history authority.
            Caller::AgentRenewal(_) => Access::Python,
            // A runtime grant is admitted only on the grant routes.
            Caller::RuntimeGrant(_) => Access::Python,
        }
    }
}

impl<S> RouteFamily<S> for ChatFamily
where
    S: Clone + Send + Sync + 'static,
    Arc<FamilyContext>: FromRef<S>,
{
    fn name(&self) -> &'static str {
        "chat"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/chat"]
    }

    // Empty until `start` has run, which only a Native or Compare entry does: the shipped
    // Proxy family declares no native surface.
    fn router(&self) -> Router<S> {
        if self.services().is_none() {
            return Router::new();
        }
        Router::new().route(
            routes::HISTORY_ROUTE,
            any(|request| routes::serve(&CHAT, request)),
        )
    }

    fn claims(&self, parts: &Parts) -> bool {
        HistoryPath::of(&parts.method, parts.uri.path()).is_some()
            && self.access(parts) != Access::Python
    }

    fn websocket(&self, state: &S) -> WsFamilyPorts {
        // The daemon publishes the shared runtime before constructing the WebSocket registry.
        Arc::<FamilyContext>::from_ref(state)
            .extension::<ChatRuntime>()
            .map_or_else(WsFamilyPorts::default, websocket_ports)
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.services.get_or_init(|| Services {
                pool: ctx.serve_pool(),
                namespace: ctx
                    .extension::<AttachmentNamespace>()
                    .map_or_else(AttachmentNamespace::default, |namespace| *namespace),
                confined: ctx
                    .extension::<ConfinedHistory>()
                    .map_or_else(ConfinedHistory::default, |confined| *confined),
                datastore: datastore_mode(ctx.home()),
                files_owner: ctx
                    .extension::<Arc<dyn FilesOwner>>()
                    .map(|owner| Arc::clone(owner.as_ref())),
                history_delete_locks: HistoryDeleteLocks::default(),
                files_home: read_files_home_view_at(&ctx.home().join("bootstrap.yaml"))
                    .ok()
                    .and_then(|view| view.files_home),
            });
            Ok(())
        })
    }
}

fn websocket_ports(runtime: Arc<ChatRuntime>) -> WsFamilyPorts {
    WsFamilyPorts {
        claims: Some(runtime.clone()),
        lifecycle: Some(runtime.clone()),
        conversation_ids: Some(runtime),
    }
}

/// Python's `is_remote_files_mode` reads only `datastore_mode`. A file that cannot be read
/// or parsed, or names another mode, leaves DELETE on Python.
fn datastore_mode(home: &Path) -> Option<DatastoreMode> {
    let text = std::fs::read_to_string(home.join("bootstrap.yaml")).ok()?;
    let yaml = serde_yaml::from_str::<serde_yaml::Value>(&text).ok()?;
    // Read the mode even when a remote bootstrap lacks its owner origin.
    match yaml.as_mapping()?.get("datastore_mode") {
        None => Some(DatastoreMode::Local),
        Some(mode) => match mode.as_str()? {
            "local" => Some(DatastoreMode::Local),
            "remote" => Some(DatastoreMode::Remote),
            _ => None,
        },
    }
}
