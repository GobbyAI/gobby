//! Wire encoding for single terminal writes.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{ControlClient, ControlError, WriteLimits, WriteRequest};

impl<S: AsyncRead + AsyncWrite + Unpin> ControlClient<S> {
    pub async fn write(&mut self, request: &WriteRequest) -> Result<Value, ControlError> {
        self.write_with_limits(request, None).await
    }

    #[cfg(unix)]
    /// Writes with separate deadlines before and after the first accepted byte.
    pub async fn write_bounded(
        &mut self,
        request: &WriteRequest,
        limits: WriteLimits,
    ) -> Result<Value, ControlError> {
        self.write_with_limits(request, Some(limits)).await
    }

    async fn write_with_limits(
        &mut self,
        request: &WriteRequest,
        limits: Option<WriteLimits>,
    ) -> Result<Value, ControlError> {
        let mut fields = json!({
            "host_terminal_id": request.host_terminal_id,
            "kind": request.kind.as_str(),
            "encoding": "utf8-b64",
            "data": BASE64.encode(&request.data),
        });
        if let Some(submit) = request.submit {
            fields["submit"] = json!(submit);
        }
        self.mutate_with_limits("write", fields, limits).await
    }
}
