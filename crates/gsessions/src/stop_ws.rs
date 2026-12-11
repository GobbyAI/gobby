//! Native WebSocket stop requests.

use chrono::Utc;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsFrame, WsHandlerError, WsSchedule,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

use crate::family::SessionServices;
use crate::http::truthy;
use crate::model::isoformat;
use crate::stop;

pub(crate) struct StopWebSocket(pub(crate) SessionServices);

impl WsClaimPort for StopWebSocket {
    fn claims(&self) -> &'static [WsClaim] {
        static CLAIMS: [WsClaim; 1] = [WsClaim {
            message_type: "stop_request",
            schedule: |_| WsSchedule::OnLoop,
        }];
        &CLAIMS
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        _message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if !truthy(frame.get("session_id")) {
                return send_error(connection, "Missing required field: session_id").await;
            }
            let Some(session_id) = frame["session_id"].as_str() else {
                return send_error(connection, "Failed to signal stop: invalid session_id").await;
            };
            let reason = match frame.get("reason") {
                None => Some("WebSocket stop request"),
                Some(Value::Null) => None,
                Some(Value::String(reason)) => Some(reason.as_str()),
                _ => return send_error(connection, "Failed to signal stop: invalid reason").await,
            };
            let signal =
                match stop::signal_stop(self.0.pool(), session_id, "websocket", reason, Utc::now())
                    .await
                {
                    Ok(signal) => signal,
                    Err(error) => {
                        return send_error(
                            connection,
                            &format!("Failed to signal stop: {}", error.message()),
                        )
                        .await;
                    }
                };
            send(
                connection,
                json!({
                    "type": "stop_response",
                    "session_id": session_id,
                    "success": true,
                    "signaled_at": isoformat(&signal.requested_at),
                }),
            )
            .await?;
            let event = json!({
                "type": "autonomous_event",
                "event": "stop_requested",
                "session_id": session_id,
                "reason": reason,
                "source": "websocket",
                "timestamp": isoformat(&Utc::now()),
            });
            // The project restricts delivery without changing Python's public envelope.
            let mut filter = event.clone();
            if let Some(project_id) = self.0.stop_project_id(session_id).await {
                filter["project_id"] = json!(project_id);
            }
            let _ = self
                .0
                .publisher()
                .publish_frames(&filter, vec![event.to_string()]);
            Ok(())
        })
    }
}

async fn send(connection: &WsConnection, value: Value) -> Result<(), WsHandlerError> {
    connection
        .sender
        .send(WsFrame::Text(value.to_string()))
        .await
        .map_err(|_| WsHandlerError)
}

async fn send_error(connection: &WsConnection, message: &str) -> Result<(), WsHandlerError> {
    send(
        connection,
        json!({"type": "error", "code": "ERROR", "message": message}),
    )
    .await
}
