//! The prepared-spawn protocol and its client operations.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{ControlClient, ControlError, reply_str};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpawnRequest {
    pub terminal_id: String,
    pub spawn_key: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    /// Spawn with exactly `env` on a host that advertises `spawn_clear_env_v1`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub clear_env: bool,
    pub cols: u16,
    pub rows: u16,
    pub commit_deadline_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reservation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserve_key: Option<String>,
}

/// The host's `spawn_prepared` reply: the child exists but is gated until
/// `spawn_commit`, or killed by `spawn_abort`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpawnPrepared {
    pub host_terminal_id: String,
    pub terminal_id: String,
    pub spawn_key: String,
    pub pgid: i64,
    pub start_time: f64,
    pub reservation_id: Option<String>,
    pub reserve_generation: Option<u64>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> ControlClient<S> {
    pub async fn spawn(&mut self, request: &SpawnRequest) -> Result<SpawnPrepared, ControlError> {
        self.spawn_themed(request, None).await
    }

    /// [`Self::spawn`] for a child that starts on the colours of the host's pane `theme_from`.
    pub async fn spawn_themed(
        &mut self,
        request: &SpawnRequest,
        theme_from: Option<&str>,
    ) -> Result<SpawnPrepared, ControlError> {
        if request.clear_env
            && self.host_epoch().is_some()
            && !self
                .capabilities()
                .iter()
                .any(|capability| capability == "spawn_clear_env_v1")
        {
            return Err(ControlError::UnsupportedCleanSpawnEnvironment);
        }
        let mut fields = serde_json::to_value(request)
            .map_err(|err| ControlError::Malformed(err.to_string()))?;
        if let Some(pane) = theme_from {
            fields["theme_from"] = json!(pane);
        }
        let reply = self.mutating("spawn", fields).await?;
        Ok(SpawnPrepared {
            host_terminal_id: reply_str(&reply, "host_terminal_id")?,
            terminal_id: reply_str(&reply, "terminal_id")?,
            spawn_key: reply_str(&reply, "spawn_key")?,
            pgid: reply
                .get("pgid")
                .and_then(Value::as_i64)
                .ok_or_else(|| ControlError::Malformed("pgid".into()))?,
            start_time: reply
                .get("start_time")
                .and_then(Value::as_f64)
                .ok_or_else(|| ControlError::Malformed("start_time".into()))?,
            reservation_id: reply
                .get("reservation_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            reserve_generation: reply.get("reserve_generation").and_then(Value::as_u64),
        })
    }

    pub async fn spawn_commit(
        &mut self,
        terminal_id: &str,
        spawn_key: &str,
        commit_deadline_ms: Option<u64>,
    ) -> Result<(), ControlError> {
        let mut fields = json!({"terminal_id": terminal_id, "spawn_key": spawn_key});
        if let Some(deadline) = commit_deadline_ms {
            fields["commit_deadline_ms"] = json!(deadline);
        }
        self.request("spawn_commit", fields).await.map(drop)
    }

    /// gterm has no abort verb: a prepared child is aborted by killing its
    /// host terminal, exactly as the Python runtime does.
    pub async fn spawn_abort(
        &mut self,
        prepared: &SpawnPrepared,
        grace_ms: u64,
    ) -> Result<(), ControlError> {
        self.kill(&prepared.host_terminal_id, grace_ms).await
    }
}
