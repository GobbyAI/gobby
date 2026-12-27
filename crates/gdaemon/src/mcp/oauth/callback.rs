//! Interactive loopback callback. Provider-controlled fields are never printed or returned.

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::constant_time_eq;
use rand::RngCore;
use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::OAuthError;

const REQUEST_LIMIT: usize = 8192;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct Callback {
    listener: TcpListener,
    pub(super) uri: Url,
}

pub(super) enum CallbackReply {
    Authorized(String),
    Denied,
}

pub(super) fn nonce() -> Result<String, OAuthError> {
    let mut random = [0_u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut random)
        .map_err(|_| OAuthError::Callback)?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

impl Callback {
    pub(super) async fn bind(existing: Option<&str>) -> Result<Self, OAuthError> {
        let requested = existing.map(existing_port).transpose()?.unwrap_or(0);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, requested))
            .await
            .map_err(|_| OAuthError::Callback)?;
        let port = listener
            .local_addr()
            .map_err(|_| OAuthError::Callback)?
            .port();
        let uri = Url::parse(&format!("http://127.0.0.1:{port}/callback"))
            .map_err(|_| OAuthError::Callback)?;
        Ok(Self { listener, uri })
    }

    pub(super) async fn wait(
        &self,
        state: &str,
        issuer: &Url,
        require_issuer: bool,
    ) -> Result<CallbackReply, OAuthError> {
        loop {
            let (mut stream, address) = self
                .listener
                .accept()
                .await
                .map_err(|_| OAuthError::Callback)?;
            if !address.ip().is_loopback() {
                continue;
            }
            let handled = tokio::time::timeout(
                CONNECTION_TIMEOUT,
                handle(&mut stream, state, issuer, require_issuer),
            )
            .await;
            if let Ok(Ok(Some(reply))) = handled {
                return Ok(reply);
            }
        }
    }
}

fn existing_port(raw: &str) -> Result<u16, OAuthError> {
    let uri = Url::parse(raw).map_err(|_| OAuthError::Callback)?;
    if uri.scheme() != "http"
        || uri.host_str() != Some("127.0.0.1")
        || uri.path() != "/callback"
        || !uri.username().is_empty()
        || uri.password().is_some()
        || uri.query().is_some()
        || uri.fragment().is_some()
    {
        return Err(OAuthError::Callback);
    }
    uri.port().ok_or(OAuthError::Callback)
}

async fn handle(
    stream: &mut TcpStream,
    state: &str,
    issuer: &Url,
    require_issuer: bool,
) -> io::Result<Option<CallbackReply>> {
    let mut bytes = [0_u8; REQUEST_LIMIT];
    let mut used = 0;
    while used < bytes.len() {
        let read = stream.read(&mut bytes[used..]).await?;
        if read == 0 {
            return Ok(None);
        }
        used += read;
        if bytes[..used].windows(4).any(|window| window == b"\r\n\r\n") {
            let result = request(&bytes[..used], state, issuer, require_issuer);
            let (status, body) = match &result {
                Some(CallbackReply::Authorized(_)) => {
                    ("200 OK", "Authorization received. Return to Gobby.")
                }
                Some(CallbackReply::Denied) => {
                    ("200 OK", "Authorization was declined. Return to Gobby.")
                }
                None => (
                    "400 Bad Request",
                    "This request could not complete OAuth authorization.",
                ),
            };
            let written = respond(stream, status, body).await;
            if result.is_none() {
                written?;
            }
            return Ok(result);
        }
    }
    respond(
        stream,
        "431 Request Header Fields Too Large",
        "OAuth callback request too large.",
    )
    .await?;
    Ok(None)
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) -> io::Result<()> {
    stream.write_all(format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    ).as_bytes()).await
}

fn request(bytes: &[u8], state: &str, issuer: &Url, require_issuer: bool) -> Option<CallbackReply> {
    let line_end = bytes.windows(2).position(|pair| pair == b"\r\n")?;
    let line = std::str::from_utf8(&bytes[..line_end]).ok()?;
    let mut fields = line.split(' ');
    if fields.next()? != "GET" {
        return None;
    }
    let target = fields.next()?.strip_prefix("/callback?")?;
    if !matches!(fields.next()?, "HTTP/1.1" | "HTTP/1.0") || fields.next().is_some() {
        return None;
    }
    let mut expected_state = None;
    let mut received_issuer = None;
    let mut code = None;
    let mut error = None;
    for (name, value) in form_urlencoded::parse(target.as_bytes()) {
        let slot = match name.as_ref() {
            "state" => &mut expected_state,
            "iss" => &mut received_issuer,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    if !constant_time_eq(expected_state?.as_bytes(), state.as_bytes()) {
        return None;
    }
    match received_issuer {
        Some(value) if Url::parse(&value).ok().as_ref() == Some(issuer) => {}
        None if !require_issuer => {}
        _ => return None,
    }
    match (code, error) {
        (Some(code), None) if !code.is_empty() => {
            Some(CallbackReply::Authorized(code.into_owned()))
        }
        (None, Some(_)) => Some(CallbackReply::Denied),
        _ => None,
    }
}
