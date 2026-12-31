use gobby_terminals::write_api::Fence;

use super::{
    ArgumentMode, CallContext, CanonicalCall, ExternalBackend, Failure, REFUSED, ServerIdentity,
};
use super::{ServerRow, TOOL_TIMEOUT, Uuid, Value};

impl ExternalBackend {
    pub(in crate::mcp) async fn worker_call(
        &self,
        context: &CallContext,
        server: &ServerRow,
        call: &CanonicalCall,
        timeout: Option<f64>,
    ) -> Result<Value, Failure> {
        let attempt = self.begin(context, call, timeout, None).await?;
        if attempt.server != ServerIdentity::from(server) {
            return Err(REFUSED);
        }
        self.invoke(
            context,
            call,
            call,
            attempt,
            self.cancel_handle(),
            ArgumentMode::AsSupplied,
        )
        .await
    }

    pub(in crate::mcp) async fn worker_refresh(
        &self,
        project: Uuid,
        row: &ServerRow,
        worker: &Fence,
    ) -> anyhow::Result<()> {
        let expected = ServerIdentity::from(row);
        self.refresh_selected(
            project,
            &row.id.to_string(),
            TOOL_TIMEOUT,
            true,
            Some(&expected),
            Some(worker),
        )
        .await?;
        Ok(())
    }
}
