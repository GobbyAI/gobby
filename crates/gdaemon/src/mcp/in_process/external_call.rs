//! A nested or rule-made call of a server the gateway's own external backend serves.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::InProcessDispatchError;
use serde_json::{Map, Value};

use crate::mcp::authority::AuthorizedScope;
use crate::mcp::compat_client::REQUEST_MAX_BYTES;
use crate::mcp::dispatch::{CallContext, CanonicalCall};
use crate::mcp::external::{ArgumentMode, ExternalBackend, ExternalCancel};
use crate::mcp::intercept;
use crate::mcp::proxy_backend::legacy_tool_result;

/// Cancels the request upstream when its caller stops waiting for it.
struct CancelOnDrop(Option<ExternalCancel>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel.cancel();
        }
    }
}

pub(super) async fn call_rule(
    backend: &Arc<ExternalBackend>,
    scope: AuthorizedScope,
    target: (&str, &str),
    mut filled: Map<String, Value>,
    written: Option<&Map<String, Value>>,
    timeout: Option<Duration>,
) -> Result<Value, InProcessDispatchError> {
    let arguments = if let Some(written) = written {
        let mut arguments = written.clone();
        for name in ["session_id", "project_path", "query"] {
            if let Some(value) = filled.remove(name) {
                arguments.entry(name).or_insert(value);
            }
        }
        arguments
    } else {
        filled.remove("prompt_text");
        filled
    };
    call(
        backend,
        scope,
        target,
        arguments,
        timeout,
        ArgumentMode::SchemaDeclared,
    )
    .await
}

/// Runs one call on `backend` under `scope`, in its dispatch project, with no rule pass. The
/// backend's failure is the tool's answer, as Python's is. `None` leaves the time limit to the
/// backend.
///
/// The request runs on its own task, so a caller dropped at its limit still tells the server
/// that the call is cancelled.
pub(super) async fn call(
    backend: &Arc<ExternalBackend>,
    scope: AuthorizedScope,
    (server, tool): (&str, &str),
    arguments: Map<String, Value>,
    timeout: Option<Duration>,
    argument_mode: ArgumentMode,
) -> Result<Value, InProcessDispatchError> {
    let call = CanonicalCall {
        server: server.to_owned(),
        tool: tool.to_owned(),
        arguments,
    };
    if matches!(argument_mode, ArgumentMode::AsSupplied)
        && serde_json::to_vec(&call.arguments).map_or(0, |encoded| encoded.len())
            > REQUEST_MAX_BYTES
    {
        return Err(InProcessDispatchError::SeamUnavailable);
    }
    let context = CallContext::new(
        scope.session_id().unwrap_or_default(),
        scope.dispatch_project_id().map(str::to_owned),
    )
    .with_authority(scope.authority().clone());
    let _ = context.authorized_scope.set(scope);
    let timeout = timeout.map(|timeout| timeout.as_secs_f64());
    let attempt = match backend.begin(&context, &call, timeout, None).await {
        Ok(attempt) => attempt,
        Err(failure) => return Ok(failure.reply(&call)),
    };
    let cancel = backend.cancel_handle();
    let mut waiting = CancelOnDrop(Some(cancel.clone()));
    let backend = Arc::clone(backend);
    let work = async move {
        match backend
            .invoke(&context, &call, &call, attempt, cancel, argument_mode)
            .await
        {
            Ok(value) => legacy_tool_result(value),
            Err(failure) => failure.reply(&call),
        }
    };
    let answer = intercept::detached(server, tool, work).await;
    waiting.0 = None;
    Ok(answer.unwrap_or_else(|lost| lost))
}
