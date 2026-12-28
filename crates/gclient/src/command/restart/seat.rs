//! Signed restart request for a spawned seat.

use std::net::SocketAddr;
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use gobby_core::signed_request::{
    request_key, request_mac, MacFields, MAC_HEADER, NONCE_HEADER, PAYLOAD_HEADER,
};
use reqwest::{header::HeaderValue, Client, Response, StatusCode};
use serde::Deserialize;
use serde_json::json;
use thiserror::Error;

const NONCE_PATH: &str = "/api/runtime/signed-request/nonce";
const RESTART_PATH: &str = "/api/admin/restart";
const NONCE_TIMEOUT: Duration = Duration::from_secs(3);
const RESTART_TIMEOUT: Duration = Duration::from_secs(75);

#[derive(Debug, Error)]
pub(super) enum SeatRestartError {
    #[error("seat restart requires a loopback daemon address")]
    Address,
    #[error("seat restart credential is malformed")]
    Credential,
    #[error("could not create the seat restart client")]
    Client,
    #[error("the daemon did not issue a valid signed request nonce")]
    Nonce,
    #[error("could not sign the seat restart request")]
    Proof,
    #[error("could not send the signed seat restart request")]
    Request,
}

#[derive(Deserialize)]
struct NonceReply {
    nonce: String,
}

/// Exchange the payload for a nonce, then send one proof bound to the restart request.
pub(super) async fn send_restart(
    address: SocketAddr,
    token: &str,
    force: bool,
    terminals: bool,
) -> Result<Response, SeatRestartError> {
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(SeatRestartError::Address);
    }
    let (payload, signature) = token
        .strip_prefix("gobby-agent-v1.")
        .and_then(|parts| parts.split_once('.'))
        .filter(|(payload, _)| !payload.is_empty() && URL_SAFE_NO_PAD.decode(payload).is_ok())
        .ok_or(SeatRestartError::Credential)?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .ok()
        .and_then(|decoded| <[u8; 32]>::try_from(decoded).ok())
        .ok_or(SeatRestartError::Credential)?;
    let payload_header = proof_header(payload).map_err(|_| SeatRestartError::Credential)?;
    let client = Client::builder()
        .connect_timeout(NONCE_TIMEOUT)
        .timeout(RESTART_TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| SeatRestartError::Client)?;
    let base = format!("http://{address}");
    let challenge = client
        .post(format!("{base}{NONCE_PATH}"))
        .timeout(NONCE_TIMEOUT)
        .json(&json!({"payload": payload}))
        .send()
        .await
        .map_err(|_| SeatRestartError::Nonce)?;
    if challenge.status() != StatusCode::OK {
        return Err(SeatRestartError::Nonce);
    }
    let NonceReply { nonce } = challenge
        .json()
        .await
        .map_err(|_| SeatRestartError::Nonce)?;
    if nonce.is_empty() {
        return Err(SeatRestartError::Nonce);
    }
    let nonce_header = proof_header(&nonce).map_err(|_| SeatRestartError::Nonce)?;
    let query = format!("force={force}&terminals={terminals}");
    let mac = request_mac(
        &request_key(&signature),
        &MacFields {
            operation: "restart",
            method: "POST",
            path: RESTART_PATH,
            query: &query,
            body: b"",
            nonce: &nonce,
            payload,
        },
    )
    .map_err(|_| SeatRestartError::Proof)?;
    let mac_header = proof_header(&mac)?;
    client
        .post(format!("{base}{RESTART_PATH}?{query}"))
        .header(PAYLOAD_HEADER, payload_header)
        .header(NONCE_HEADER, nonce_header)
        .header(MAC_HEADER, mac_header)
        .send()
        .await
        .map_err(|_| SeatRestartError::Request)
}

fn proof_header(value: &str) -> Result<HeaderValue, SeatRestartError> {
    let mut header = HeaderValue::from_str(value).map_err(|_| SeatRestartError::Proof)?;
    header.set_sensitive(true);
    Ok(header)
}
