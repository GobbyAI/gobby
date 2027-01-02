use gobby_core::admission::{self, Admission, Caller};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::Call;
use crate::mcp::authority::EffectAuthority;
use crate::mcp::call_tool::{self, WrapperRead};
use crate::mcp::caller_sessions::OperatorResolutionError;
use crate::mcp::dispatch::{CallContext, OperatorAfterCaller};
use crate::mcp::session::OwnerKey;

const SELECTORS: [&str; 2] = ["session_id", "project_id"];

pub(super) fn invalid_selectors(parameters: &Map<String, Value>) -> bool {
    SELECTORS
        .iter()
        .any(|key| call_tool::text_param(parameters, key).is_none())
}

impl Call<'_> {
    pub(super) fn read_operator_wrapper(
        &self,
        parameters: &Map<String, Value>,
    ) -> Option<WrapperRead> {
        if let Some(read) = call_tool::read_wrapper(parameters) {
            return Some(read);
        }
        if self.tools.sessions().operator_store().is_none()
            || !self.has_operator_admission()
            || !invalid_selectors(parameters)
        {
            return None;
        }
        // Recover the route only. The native resolver receives the original selectors.
        let mut route = parameters.clone();
        for key in SELECTORS {
            if call_tool::text_param(parameters, key).is_none() {
                route.remove(key);
            }
        }
        call_tool::read_wrapper(&route)
    }

    fn has_operator_admission(&self) -> bool {
        matches!(
            admission::of(self.parts),
            Admission::Admitted(Caller::Browser { .. } | Caller::ApiKey { .. })
        )
    }

    pub(super) async fn operator_context(
        &self,
        wrapper: &Map<String, Value>,
        external_project: Option<&str>,
    ) -> Option<Result<CallContext, String>> {
        let store = self.tools.sessions().operator_store()?;
        if !self.has_operator_admission() {
            return None;
        }
        let Some(pool) = self.metrics_pool else {
            return Some(Err("Caller session store unavailable".to_owned()));
        };
        let Ok(authority) = EffectAuthority::from_verified(self.parts, pool).await else {
            return Some(Err("Caller credential required".to_owned()));
        };
        // Read the outer fields. The wrapper decoder can also obtain a target project
        // from nested arguments for legacy routing; that value is never caller identity.
        let Some(session) = call_tool::text_param(wrapper, "session_id") else {
            return Some(Err("session_id must be a string".to_owned()));
        };
        let Some(project) = call_tool::text_param(wrapper, "project_id") else {
            return Some(Err("project_id must be a string".to_owned()));
        };
        let session = session.as_deref().filter(|value| !value.is_empty());
        let project = project
            .as_deref()
            .filter(|value| !value.is_empty())
            .or(external_project.filter(|value| !value.is_empty()));
        let result = store
            .resolve_mcp_operator(self.parts, session, project)
            .await;
        Some(match result {
            Ok(scope) => {
                let mut context = CallContext::new(
                    scope.session.unwrap_or_default(),
                    scope.dispatch_project.or_else(|| scope.project.clone()),
                )
                .with_authority(authority);
                if let Some(owner) = OwnerKey::of(&self.parts.extensions)
                    && let Ok(session) = Uuid::parse_str(&context.session_id)
                    && let Some(project) = scope
                        .project
                        .as_deref()
                        .and_then(|id| Uuid::parse_str(id).ok())
                {
                    let caller = OperatorAfterCaller {
                        owner,
                        session,
                        project,
                    };
                    context.operator_setup = Some(caller.clone());
                    if self.native_ticket.is_some() {
                        context.operator_after = Some(caller);
                    }
                }
                Ok(context)
            }
            Err(OperatorResolutionError::SelectorForbidden) => {
                Err("Session selection requires a credential bound to that session".to_owned())
            }
            Err(OperatorResolutionError::ProjectNotFound(reference)) => Err(format!(
                "project_id '{reference}' not found. Use a valid project UUID or name."
            )),
            Err(OperatorResolutionError::RunIdentity(detail)) => Err(detail.to_owned()),
            Err(OperatorResolutionError::StoreUnavailable) => {
                Err("Caller session store unavailable".to_owned())
            }
            Err(OperatorResolutionError::SessionRequired) => {
                if let Some(reference) = session {
                    Err(format!(
                        "session_id '{reference}' not found. Use a session UUID, <project>#N, or local #N reference."
                    ))
                } else {
                    Err("Wrapper caller session could not be resolved".to_owned())
                }
            }
        })
    }
}
