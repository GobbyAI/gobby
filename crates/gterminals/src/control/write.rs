//! Wire encoding for batched terminal writes.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{ControlClient, ControlError, WriteBatchTarget, WriteLimits};

impl<S: AsyncRead + AsyncWrite + Unpin> ControlClient<S> {
    /// Writes every target's operations in one host request; the reply's
    /// `results` carries one entry per target.
    pub async fn write_batch(
        &mut self,
        targets: &[WriteBatchTarget],
    ) -> Result<Value, ControlError> {
        self.write_batch_with_limits(targets, None).await
    }

    #[cfg(unix)]
    pub(crate) async fn write_batch_bounded(
        &mut self,
        targets: &[WriteBatchTarget],
        limits: WriteLimits,
    ) -> Result<Value, ControlError> {
        self.write_batch_with_limits(targets, Some(limits)).await
    }

    async fn write_batch_with_limits(
        &mut self,
        targets: &[WriteBatchTarget],
        limits: Option<WriteLimits>,
    ) -> Result<Value, ControlError> {
        let targets: Vec<Value> = targets
            .iter()
            .map(|target| {
                let operations: Vec<Value> = target
                    .operations
                    .iter()
                    .map(|operation| {
                        json!({
                            "kind": operation.kind.as_str(),
                            "encoding": "utf8-b64",
                            "data": BASE64.encode(&operation.data),
                            "delay_ms": operation.delay_ms,
                        })
                    })
                    .collect();
                json!({
                    "recipient_id": target.recipient_id,
                    "host_terminal_id": target.host_terminal_id,
                    "operations": operations,
                })
            })
            .collect();
        self.mutate_with_limits("write_batch", json!({"targets": targets}), limits)
            .await
    }
}
